// Workspace: a registered directory exposed as a sandboxed filesystem
// plus search and graph. Reads and writes of user paths route through the
// cap-std `RootedFs` core and the editable-text gate; tree listings walk
// paths from the root, resolving prefixes through
// `fs_ops::resolve_safe_strict`. Per-workspace metadata (index, graph,
// sessions, tokens, trash, report) lives outside the user's notes
// tree under ~/.chan/workspaces/<metadata_key>/.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::dashboard::{self, DashboardConfig, ScreensaverTheme};
use crate::drafts::{self, DraftRef};
use crate::error::{ChanError, Result};
use crate::fs_ops;
use crate::graph::{FileRecord, GraphView};
use crate::index::{
    BuildOptions, BuildSummary, Index, Mode as SearchMode, SearchAggression, SearchResult,
};
use crate::lock::WorkspaceLock;
use crate::markdown;
use crate::paths::{ensure_workspace_metadata_dirs_in, WorkspacePaths};
use crate::registry::KnownWorkspace;
use crate::report::{ReportFanOut, ReportSlot, ReportState};
use crate::rooted_fs::{
    canonical_posix, describe_cap_file_kind, CopyFolder, CopySource, DiskSide, FolderRemoval,
    JudgedLook, Look, MadeFolder, MissingFolders, MoveRefused, OpenStage, OwnedFolder, PutBack,
    Reclassified, RenameLook, RootedFs, StagedCopy, StagedWrite,
};
use crate::trash::{self, TrashEmptyReport, TrashEntry, TRASH_RETENTION_SECS};
use crate::watch::{WatchCallback, WatchEvent, WatchHandle, WatchKind};
use crate::{Report, ReportScope};

pub use crate::fs_ops::{AtomicWriteKind, AtomicWriteSink, Committed, Published, WriteFailure};
pub use crate::rooted_fs::RenameDestination;

#[path = "workspace_listed_files.rs"]
mod listed_files;
pub use listed_files::ListedFiles;

#[path = "workspace_promotion.rs"]
mod promotion;
#[cfg(any(test, feature = "test-hooks"))]
pub use promotion::promotion_hooks;
pub use promotion::{
    PromotionMode, PromotionPlan, PromotionRefusal, PromotionRetirement, PublishArm,
    PublishedPromotion, SettledPromotion, StagedPromotion,
};

#[path = "workspace_removal.rs"]
mod removal;
#[cfg(any(test, feature = "test-hooks"))]
pub use removal::removal_hooks;
pub(crate) use removal::replay_staged;
pub use removal::{
    ForgetRemoved, Forgot, RemovalCheck, RemovalContent, RemovalFailure, RemovalIssued,
    RemovalMode, RemovalPlan, RemovalProgress, RemovalRelease, RemovalReservation, StagedRemoval,
};

/// Canonical editable-content threshold. It caps new `write_text` content,
/// buffered editor opens, and incremental indexing; the server reports this
/// same value as `max_editable_bytes` so those paths cannot disagree.
/// Markdown / txt notes are human-authored; 2 MiB is roughly 2M characters
/// of dense English, far past any realistic note. Anything larger is almost
/// certainly either a bug, a binary file mislabelled with `.md`, or an LLM
/// tool running away. Legacy files above the threshold remain editable only
/// within their existing semantic write budget and stay available through
/// chunked reads, but are not buffered or incrementally indexed.
pub const TEXT_WRITE_LIMIT: u64 = 2 * 1024 * 1024;

/// The largest editor-session recovery record a reader accepts, the most the
/// editor-session store ([`Workspace::editor_sessions`]) writes to one file
/// whole, and the most a look ([`Workspace::look`]) reads. A record is read
/// whole into memory, so this is an allocation bound, and it deliberately
/// does not track the transfer ceiling, which a person sets for uploads and
/// transfers. A document session holds a text only once the record of that
/// text over itself fits under it, so every text a session can hold is
/// within it, whatever the transfer ceiling is.
pub const RECOVERY_RECORD_LIMIT: u64 = 50 * 1024 * 1024;

/// Chunk size for streaming editable text reads. Large enough to amortize
/// syscalls, small enough that the editor can paint early on large files.
pub const TEXT_READ_CHUNK_SIZE: usize = 64 * 1024;

/// Chunk size for bounded opaque-byte reads.
pub const BINARY_STREAM_CHUNK_SIZE: usize = 64 * 1024;

/// File written to `paths.graph_dir` before `rebuild_graph` starts
/// and removed after `Index::build_all` commits. Its presence at
/// `Workspace::open` time means a previous reindex did not run to
/// completion: the graph may have been rebuilt while the search
/// index never reached `bm25.commit()`, so graph + index can
/// disagree about freshness. The next open seeds a supervised full
/// rebuild while `Workspace::needs_rebuild()` keeps readiness truthful.
const REBUILD_MARKER: &str = "rebuild.inprogress";

/// Persisted form of the in-process rename log, kept under
/// `paths.graph_dir`. Carries every `(old_path -> current_path)`
/// pair the workspace has accumulated since the last `reindex`. The
/// editor batches link rewrites across multiple renames using this
/// table, so losing it on a crash silently breaks the chain: a
/// rename A->B followed by B->C would, on restart, not know that
/// the original A name now points at C. Persisting after every
/// append rebuilds that knowledge on the next open. Cleared
/// together with the in-memory map at the end of `reindex_with`.
const RENAME_LOG_FILE: &str = "rename_log.json";

/// Pending-writes journal: a JSON map of `{rel_path: PendingOp}`
/// kept under `paths.graph_dir`. Every per-file mutation
/// (`index_file`, `forget_file`) adds an entry before touching
/// graph/index and removes it after both backends commit, all
/// serialized via `Workspace.write_serial`. The journal exists because
/// the per-file op is not a single transaction: the graph commit
/// runs first (sqlite), the index commit runs second (tantivy +
/// vectors), and a crash between them leaves graph and index
/// disagreeing about the file. On the next `Workspace::open` any
/// entries still in the journal seed supervised replay, which
/// `needs_replay_writes()` reports.
const PENDING_WRITES_FILE: &str = "pending_writes.json";

/// Store `value` in `slot` and report whether that changed it, the shape
/// every dashboard setter hands to `update_dashboard`.
fn replace_if_changed<T: PartialEq>(slot: &mut T, value: T) -> bool {
    if *slot == value {
        return false;
    }
    *slot = value;
    true
}

/// What `replay_pending_writes` should do for a journaled entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum PendingOp {
    /// The mutation in flight was an upsert. Replay re-runs the
    /// indexer against the file at its current on-disk state. If
    /// the file is gone (deleted between the crash and the replay)
    /// the replay degrades to a forget, since "rel was being
    /// indexed but no longer exists" is unambiguous.
    Index,
    /// The mutation in flight was a forget. Replay re-runs the
    /// forget, idempotent against an already-cleaned backend.
    Forget,
}

/// User-facing search knobs. The mode defaults to Hybrid (BM25 +
/// dense, RRF-fused) when the binary is built with `embeddings`,
/// otherwise the facade falls back to BM25 with `ready: false`.
#[derive(Debug, Clone, Default)]
pub struct SearchOpts {
    pub mode: SearchMode,
    /// Hard cap on results returned. Defaults to 50 when 0.
    pub limit: u32,
    /// Optional subdir scope (relative to workspace root). When set,
    /// only paths under this prefix are returned. None = whole
    /// workspace. Filtering is post-rank: the index doesn't track
    /// scope, the Workspace does.
    pub scope: Option<String>,
}

pub use fs_ops::TreeEntry;

/// One entry of a single-directory listing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStat {
    pub size: u64,
    /// Last modification time as Unix seconds. Coarse, useful for
    /// display and for the graph DB which stores i64 seconds.
    pub mtime: Option<i64>,
    /// Last modification time as Unix nanoseconds. Fits an i64
    /// until year 2262. The token `write_text_if_unchanged` compares:
    /// on filesystems with sub-second mtime (ext4 / xfs / APFS /
    /// btrfs) it tells apart two edits within the same wall-clock
    /// second, and on filesystems that only carry seconds it resolves
    /// whole seconds only. A timestamp can stay equal across a write, so
    /// the mtime alone never proves the disk is unchanged; callers
    /// that pass the bytes they last observed (`expected_disk`) get a
    /// matching token checked against the file's content too. `None`
    /// when the platform reports no modification time or it does not
    /// fit (before the Unix epoch, past 2262); an existing file with
    /// no token always fails that check as a conflict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_ns: Option<i64>,
    pub is_dir: bool,
}

/// Sandboxed classification of a workspace-relative path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspacePath {
    Missing,
    Regular(FileStat),
    Directory(FileStat),
    Special(fs_ops::PathKind),
}

/// What [`Workspace::remove_if_empty`] did with its path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmptyRemoval {
    /// The file was empty, and is in the trash.
    Removed,
    /// The path holds something other than an empty regular file, and it
    /// stays at its name.
    Kept,
    /// The file the removal moved aside held something, and another file
    /// took its name meanwhile: it is kept beside that name, at this
    /// root-relative path.
    KeptBeside(String),
}

/// Successful strict write preflight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WritableFile {
    /// Existing target stat, or `None` when the write will create it.
    pub stat: Option<FileStat>,
}

/// Opaque-byte reader that synchronously reads at most [`BINARY_STREAM_CHUNK_SIZE`] bytes per call on the caller's thread.
pub struct BoundedFileReader {
    pub(crate) stat: FileStat,
    pub(crate) slice: (u64, u64),
    /// Open handle, already positioned at the slice start. Chunks are read on
    /// the consumer's own thread rather than by a producer running ahead of
    /// it, so a bulk transfer costs the lane worker that is already reading it
    /// and no second thread.
    pub(crate) file: Option<cap_std::fs::File>,
    pub(crate) remaining: u64,
}

impl BoundedFileReader {
    /// Metadata from the open file handle that supplies the byte stream.
    pub fn stat(&self) -> &FileStat {
        &self.stat
    }

    /// `(start, len)` of the byte window this reader streams, clamped
    /// against the open handle's size. A whole-file reader reports
    /// `(0, size)`. Callers derive framing (e.g. HTTP `Content-Range`)
    /// from this so their headers always match the bytes streamed.
    pub fn slice(&self) -> (u64, u64) {
        self.slice
    }
}

impl Iterator for BoundedFileReader {
    type Item = Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            self.file = None;
            return None;
        }
        use std::io::Read as _;
        let file = self.file.as_mut()?;
        let want = self.remaining.min(BINARY_STREAM_CHUNK_SIZE as u64) as usize;
        let mut chunk = vec![0u8; want];
        let count = match file.read(&mut chunk) {
            // Framing comes from the open handle's stat so callers can declare
            // one stable representation. Growth is ignored after `remaining`
            // reaches zero; shrinkage must fail the consumer instead of
            // silently producing fewer bytes than its declared response or tar
            // entry.
            Ok(0) => {
                let short_by = self.remaining;
                self.remaining = 0;
                self.file = None;
                return Some(Err(ChanError::Io(format!(
                    "file shortened during bounded read with {short_by} bytes remaining"
                ))));
            }
            Ok(count) => count,
            Err(error) => {
                self.remaining = 0;
                self.file = None;
                return Some(Err(ChanError::from(error)));
            }
        };
        chunk.truncate(count);
        self.remaining -= count as u64;
        Some(Ok(chunk))
    }
}

/// Ordered events produced by `Workspace::read_text_with_stat_chunked`.
pub enum TextReadEvent<'a> {
    /// Metadata from the open file handle. This is emitted before
    /// chunks so editor callers can keep the CAS token tied to the
    /// bytes being streamed.
    Meta(&'a FileStat),
    /// A valid UTF-8 chunk from the file.
    Chunk(&'a str),
    /// The file was read to EOF.
    Done,
}

/// A wiki-link resolved to an actual workspace file. `path` is the
/// POSIX rel path of the file that exists today; `anchor` is the
/// `#section` fragment from the original target, passed through
/// unchanged. `kind` is the graph-recorded node kind (file vs
/// contact); callers (the editor) use it to render a kind-aware
/// pill without re-parsing the target's frontmatter. See
/// `Workspace::resolve_link` for the resolution rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedLink {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
    /// Defaults to `File` when the graph hasn't indexed the target
    /// yet (fresh file, indexer behind), or when a future variant
    /// is introduced and an older client deserializes the response.
    /// `#[serde(default)]` keeps wire compatibility with payloads
    /// that omit the field entirely.
    #[serde(default)]
    pub kind: crate::graph::NodeKind,
    /// True when `path` is a directory rather than a file. Directory
    /// links open the file browser at that folder instead of the text
    /// editor. `#[serde(default)]` keeps wire compatibility with older
    /// payloads that omit the field.
    #[serde(default)]
    pub is_dir: bool,
}

/// Result of `Workspace::rename_with_link_rewrite`. Captures both halves
/// of the operation: which files physically moved, and which other
/// files had their content rewritten to keep links valid.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenameOutcome {
    /// Every `(old_path, new_path)` pair the rename moved, sorted by old
    /// path. One entry for a file, one per regular-file descendant for a
    /// directory, and none for a no-op.
    pub renamed: Vec<(String, String)>,
    /// Source files whose markdown contents were rewritten to point
    /// at the new locations. Workspace-rooted POSIX paths (post-rename).
    pub rewritten: Vec<String>,
    /// Source files where the rewrite was aborted because the file
    /// changed between read and write (CAS conflict). The rename
    /// itself still stands; a follow-up reindex + rewrite-retry can
    /// reconcile these later.
    pub conflicts: Vec<String>,
}

/// A rename [`Workspace::plan_rename`] planned with nothing changed, which
/// [`Workspace::rename_planned`] issues later, on any thread: what the
/// rename checked, what it found at both ends, what it moves if its rename
/// answers true (one that answers false moves nothing), and the deletes
/// under a folder source that had not finished. It holds no handle.
#[derive(Clone, Debug)]
pub struct RenamePlan {
    look: RenameLook,
    from: String,
    to: String,
    renamed: Vec<(String, String)>,
    entries: usize,
    unread: usize,
    unsettled: Vec<String>,
}

impl RenamePlan {
    /// The source's workspace-relative path, as the rename log spells it:
    /// without a leading `./` or a trailing `/`.
    pub fn from_path(&self) -> &str {
        &self.from
    }

    /// The destination's workspace-relative path, spelled as
    /// [`from_path`](Self::from_path) is.
    pub fn to_path(&self) -> &str {
        &self.to
    }

    /// What the plan found at the destination: nothing, or the source
    /// itself.
    pub fn destination_class(&self) -> RenameDestination {
        self.look.destination()
    }

    /// Whether the source is a folder; it is a regular file otherwise.
    pub fn is_folder(&self) -> bool {
        self.look.is_folder()
    }

    /// Whether the two paths are the same path: no walk was made, and no
    /// rename will be.
    pub fn is_noop(&self) -> bool {
        self.look.is_noop()
    }

    /// Every `(old_path, new_path)` pair a rename of this plan moves when
    /// it answers true, as [`RenameOutcome::renamed`] answers them for the
    /// same tree: a file's one pair; one pair per regular file under a
    /// folder, sorted by old path; a folder's own pair where no file is
    /// under it; none for a same-path plan. A plan onto another name of the
    /// source itself that is not the same path (a hard link, a symlink
    /// alias, a spelling that differs only in case on a filesystem that
    /// folds it) holds its pairs too, but its rename can answer false, which
    /// moves nothing, and the one-call rename then answers no pair.
    pub fn renamed(&self) -> &[(String, String)] {
        &self.renamed
    }

    /// The entries the walk of a folder kept, its folders and files and the
    /// folder itself; 1 for a file, and 0 for a same-path plan.
    pub fn entry_count(&self) -> usize {
        self.entries
    }

    /// The entries the walk of a folder could not read. A plan with any is
    /// incomplete: what is under them is missing from
    /// [`renamed`](Self::renamed).
    pub fn unread(&self) -> usize {
        self.unread
    }

    /// The sources of the deletes under a folder source that had not
    /// finished when the plan was made, sorted, each once. Each such delete
    /// keeps what is left of its source under its hidden name in the folder
    /// that holds that source, and only its intent says where, until the
    /// replay at the workspace's next open settles it there: a rename of the
    /// folder would take that hidden name where the replay does not look, so
    /// a caller refuses a plan with any. A delete that is only reserved,
    /// with nothing of its source moved, is not among them. Empty for a file
    /// and for a same-path plan.
    pub fn unsettled(&self) -> &[String] {
        &self.unsettled
    }

    /// The pairs of [`renamed`](Self::renamed) that move a file: all of
    /// them but the folder's own pair, which a plan of a folder holds where
    /// its walk found no file pair (a folder with no file under it, or one
    /// whose files could not be read).
    fn moved_files(&self) -> impl Iterator<Item = (&String, &String)> + '_ {
        self.renamed
            .iter()
            .filter(|(old, new)| !(self.is_folder() && *old == self.from && *new == self.to))
            .map(|(old, new)| (old, new))
    }
}

/// What the walk of a rename's source folder found: each file under it
/// paired with its path under the destination, how many entries the walk
/// kept, and how many it could not read.
struct RenameTree {
    pairs: HashMap<String, String>,
    entries: usize,
    unread: usize,
}

/// The link rewrite of renames [`Workspace::record_renames`] recorded: the
/// rename log as it stood once they were recorded, and the files they moved.
/// [`rewrite`](Self::rewrite) is its pure function. It holds no handle.
#[derive(Clone, Debug)]
pub struct RewritePlan {
    /// Each old path the log holds, mapped to the path it has now.
    effective: HashMap<String, String>,
    /// `effective` with the stems of its `.md` pairs added.
    augmented: HashMap<String, String>,
    /// Each file the recorded renames moved, by its new path, mapped to its
    /// old path.
    moved: HashMap<String, String>,
}

impl RewritePlan {
    /// The plan of `effective`, each old path mapped to its current path, for
    /// the files `moved` moved (old path, new path).
    fn new<'a>(
        effective: HashMap<String, String>,
        moved: impl IntoIterator<Item = (&'a String, &'a String)>,
    ) -> Self {
        // Wiki-link targets are stored in the graph extensionless
        // (`[[old]]` -> dst "old"), per chan's wiki convention. The
        // markdown rewriter resolves them the same way; `normalize_href`
        // returns the bare stem. Augment the effective mapping with
        // extensionless pairs so both backlinks lookups and the rewrite
        // callback succeed for either form.
        let mut augmented = effective.clone();
        for (old, new) in &effective {
            if let (Some(old_stem), Some(new_stem)) =
                (old.strip_suffix(".md"), new.strip_suffix(".md"))
            {
                augmented.insert(old_stem.to_string(), new_stem.to_string());
            }
        }
        // Reverse view of the moved files so a file that moved can recover
        // its pre-rename directory for the rewriter's source-dir resolution.
        // Files that did not move fall through and treat their current dir
        // as the source dir on both sides.
        let moved = moved
            .into_iter()
            .map(|(old, new)| (new.clone(), old.clone()))
            .collect();
        Self {
            effective,
            augmented,
            moved,
        }
    }

    /// The text `text` of the file whose current path is `path`, rewritten
    /// as [`Workspace::rename_with_link_rewrite`] rewrites it, or `None`
    /// where no link changes: each link whose target a recorded rename moved
    /// is made to name the target's current path, and in a file the recorded
    /// renames moved each link to a file that did not move is made relative
    /// to the file's new folder. A rewritten link is relative (a
    /// workspace-rooted one is made relative, a wiki link takes `./` or
    /// `../`) and keeps its query and anchor. It reads and writes nothing and
    /// takes no lock; a path no file has is answered by the text alone.
    /// `path` is spelled as the rename log spells paths, as
    /// [`RenamePlan::from_path`] is: a path spelled otherwise is read as a
    /// file that did not move.
    ///
    /// It has two limits. A file the recorded renames moved is taken to hold
    /// its text from before its rename, its relative links resolving from
    /// its old folder: given the text `rewrite` answered, they resolve from
    /// the old folder again, and the answer is another, wrong text, or none
    /// where a link then leads out of the root. And a link that names a path
    /// the log maps onward is rewritten whoever holds that name now: the log
    /// cannot tell a link to the name's earlier holder from one to its
    /// present holder (a name one rename left and a later rename took), on a
    /// first visit as on a second; the one-call rename shares this, and a
    /// reindex, which clears the log, ends it. So every file, moved or not,
    /// is given to `rewrite` once per recorded plan.
    pub fn rewrite(&self, path: &str, text: &str) -> Option<String> {
        let old = self.moved.get(path).map_or(path, String::as_str);
        let old_dir = parent_dir(old);
        let new_dir = parent_dir(path);
        markdown::links::rewrite_link_targets(text, |link| {
            rewrite_href_for_move(link, &old_dir, &new_dir, &self.augmented)
        })
    }
}

/// The files a link rewrite visits ([`Workspace::rewrite_candidates`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewriteCandidates {
    /// Each file's current path, once, sorted.
    pub paths: Vec<String>,
    /// Whether the graph answered every query asked of it: false where it
    /// could not be opened or read, `paths` then holding what it answered
    /// before.
    pub complete: bool,
}

/// What [`Workspace::rewrite_candidate`] did with one file.
#[derive(Debug)]
pub enum RewriteStep {
    /// The file held a link the plan rewrites and holds the new text now:
    /// its stat after the write.
    Rewritten(FileStat),
    /// No link of the file changes; nothing was written.
    Unchanged,
    /// The path does not name a note the graph indexes (`.md`, `.txt`);
    /// nothing was looked at, and the judgment given was let go unused.
    NotIndexable,
    /// The file's bytes are not UTF-8; nothing was written.
    NotUtf8,
    /// The judged file was read, and its folder was gone when the stage for
    /// the new text was to be opened in it; nothing was made.
    Missing,
    /// The name no longer holds the judged file unwritten, at the read or
    /// at the publication (another file put there after the judgment, no
    /// entry, a folder on the way gone, or the judged file written since
    /// its judgment), or the file changed while it was read: what has the
    /// name was kept, and nothing was written.
    Changed,
    /// The step failed, and nothing of the new text is at the name.
    Failed(ChanError),
    /// The step failed after the new text may have taken the name.
    Unconfirmed(ChanError),
}

/// The most keys one graph query of [`Workspace::rewrite_candidates`] or of
/// [`Workspace::preview_rewrite`] holds, so that each is one statement: one
/// reader checkout each in the first, all on its snapshot's one checkout in
/// the second.
const REWRITE_KEYS_PER_QUERY: usize = 500;

/// How many pairs, or entries of the rename log, the one-pass redirect of
/// [`Workspace::preview_rewrite`] ([`redirected`]) works through between two
/// asks of its cancel.
const REDIRECT_PAIRS_PER_POLL: usize = 1024;

/// The link rewrite of a move, planned before any of its renames
/// ([`Workspace::preview_rewrite`]): the rename log's revision as planning
/// read it with the log, each planned item, and the notes to visit, each
/// with its path at planning, how planning reached it, whether the caller's
/// live check took it and its identity. [`stands`](Self::stands) reserves
/// the publication of the move's record where nothing changed the log since
/// planning read it, and [`project`](Self::project) answers the notes to
/// visit once the renames that answered true are recorded, each with its
/// identity; on the Windows folder path
/// [`reopen_after_record`](Self::reopen_after_record) runs once the renames
/// are recorded, before the projection. It takes no lock. It holds the open handles of its identity pins until
/// it is dropped, or projected, which hands each kept note's pin to its
/// target and lets the others go.
///
/// A candidate keeps its path at planning, `now`: a backlink's source taken
/// through the log as planning read it, a moved file's old path, or a
/// destination of that log itself. A backlink's source as the graph gave it,
/// the key it links to and the log are not kept: `now` folds in all that the
/// projection reads of them. Beside `now` is how planning reached the
/// candidate, any of three at once: as a backlink, as a destination, or as
/// the moved file of which planned items.
///
/// A candidate's identity is what its visit compares with the file its path
/// holds then. A live candidate has none of its own: the caller compares the
/// session it captured at planning. Any other is pinned where planning found
/// a regular file at its path within the allowance: planning's judgment of
/// that file kept open, so the file's number is given to no other file
/// while the pin lives. It is unpinned, holding nothing to compare with,
/// where planning found no regular file there, where the allowance had run
/// out and where the look failed. Pins are given in the order of the
/// candidates' planned paths, a moved file's and a destination's included,
/// each taking one of the allowance planning read at its start. A moved
/// file, not live at planning, keeps its pin across its rename, since a
/// rename keeps a file's node; where the caller's live check took it and
/// none of its items renamed, [`project`](Self::project) makes it live and
/// lets its pin go.
///
/// The one exception is the Windows folder path: a file a folder item of
/// the move holds, on Windows alone, since only there a handle open inside
/// a folder refuses the folder's rename. Planning records it in place of
/// pinning it, within the allowance as a pin is: it reads the file through
/// one handle, keeps the identity read from that handle and the length and
/// SHA-256 of the bytes read through it, and drops the handle.
/// [`reopen_after_record`](Self::reopen_after_record) opens it again after
/// the renames and keeps that handle as its pin only where it is still the
/// file recorded, holding the bytes recorded.
#[derive(Debug)]
pub struct RewritePreview {
    /// The rename log's revision, read with the log under its mutex.
    revision: u64,
    /// The rename log's revision itself, shared with its workspace.
    log_revision: Arc<std::sync::atomic::AtomicU64>,
    /// Each planned item, in the order the plans were given.
    items: Vec<PlannedItem>,
    /// The candidates, by planned path, ties by path at planning.
    candidates: Vec<PlannedCandidate>,
}

/// A planned item of a [`RewritePreview`]: its plan's source and
/// destination, which match it to a recorded plan, the plan's pairs, and
/// whether its source is a folder.
#[derive(Debug)]
struct PlannedItem {
    from: String,
    to: String,
    pairs: Vec<(String, String)>,
    folder: bool,
}

/// A candidate of a [`RewritePreview`]: its path at planning, how planning
/// reached it, whether it is live, and its identity.
#[derive(Debug, Default)]
struct PlannedCandidate {
    /// Its path at planning.
    now: String,
    /// A link edge of the graph leads from it into a key.
    backlink: bool,
    /// The log as planning read it maps an old name to it.
    destination: bool,
    /// The planned items, by index, that move it from `now`.
    moved: Vec<usize>,
    /// The caller's live check took it and no planned item moves it: the
    /// identity planning takes of it is the session the caller captured.
    live: bool,
    /// The caller's live check took its path at planning, a moved file's
    /// included, for [`RewritePreview::project`] to make it live where none
    /// of its items renamed.
    had_live: bool,
    /// What planning holds of it to compare at its visit.
    identity: Identity,
}

impl PlannedCandidate {
    /// Whether planning reached it as a destination alone.
    fn only_destination(&self) -> bool {
        self.destination && !self.backlink && self.moved.is_empty()
    }
}

/// What planning holds of a note's identity, for its visit to compare with
/// the file its path holds then.
#[derive(Debug, Default)]
enum Identity {
    /// The caller's live check took it: no pin is taken, and the caller
    /// compares the session it captured at planning.
    Live,
    /// The regular file planning judged at its path, held open.
    Pinned(IdentityPin),
    /// On the Windows folder path, what planning read of the file at its
    /// path through a handle it dropped, until
    /// [`RewritePreview::reopen_after_record`] reopens it as a pin or leaves
    /// it unpinned.
    Recorded(crate::file_identity::ContentRecord),
    /// Nothing to compare with: planning found no regular file at its path
    /// (no entry, a folder or a special file), the allowance had run out,
    /// the look or the record failed, the reopen refused the record, or the
    /// pin was let go.
    #[default]
    Unpinned,
}

/// An identity pin: planning's judgment of the file at a note's path, kept
/// open so the file's number is given to no other file while it lives.
/// Under test hooks its mark counts it under its workspace's graph
/// directory, by the node its own handle holds.
#[derive(Debug)]
struct IdentityPin {
    judgment: crate::FileJudgment,
    #[cfg(any(test, feature = "test-hooks"))]
    _mark: crate::file_identity::pin_hooks::PinMark,
}

impl IdentityPin {
    /// Keep `judgment` as a pin of `workspace`. Under test hooks the mark
    /// takes the node read from the judgment's own handle; where that read
    /// fails the judgment is let go and the answer is `None`, so no pin is
    /// held that the count does not see.
    fn hold(workspace: &Workspace, judgment: crate::FileJudgment) -> Option<Self> {
        #[cfg(any(test, feature = "test-hooks"))]
        let mark = crate::file_identity::pin_hooks::register(
            &workspace.paths.graph_dir,
            judgment.held_node().ok()?,
        );
        #[cfg(not(any(test, feature = "test-hooks")))]
        let _ = workspace;
        Some(Self {
            judgment,
            #[cfg(any(test, feature = "test-hooks"))]
            _mark: mark,
        })
    }
}

/// The new path of each old path of the pairs of `items`, for exact lookups.
fn pair_moves<'a>(items: impl IntoIterator<Item = &'a PlannedItem>) -> HashMap<&'a str, &'a str> {
    items
        .into_iter()
        .flat_map(|item| &item.pairs)
        .map(|(old, new)| (old.as_str(), new.as_str()))
        .collect()
}

/// `path` through `moves`: the new path of the pair whose old path it is,
/// else `path` itself.
fn moved_path<'a>(moves: &HashMap<&str, &'a str>, path: &'a str) -> &'a str {
    moves.get(path).copied().unwrap_or(path)
}

/// Which of `items` renamed, each matched to a plan of `renamed` by its
/// source and destination, and the new path of each old path of the pairs
/// of those that did ([`pair_moves`]).
fn renamed_moves<'a>(
    items: &'a [PlannedItem],
    renamed: &[&RenamePlan],
) -> (Vec<bool>, HashMap<&'a str, &'a str>) {
    let recorded: HashSet<(&str, &str)> = renamed
        .iter()
        .map(|plan| (plan.from_path(), plan.to_path()))
        .collect();
    let item_renamed: Vec<bool> = items
        .iter()
        .map(|item| recorded.contains(&(item.from.as_str(), item.to.as_str())))
        .collect();
    let moves = pair_moves(
        items
            .iter()
            .zip(&item_renamed)
            .filter(|(_, renamed)| **renamed)
            .map(|(item, _)| item),
    );
    (item_renamed, moves)
}

impl RewritePreview {
    /// Reserve the publication of the move's record where nothing changed
    /// the rename log since planning read it: one compare-and-swap of the
    /// log's revision from the even revision planning read to the next, odd
    /// one, answering the reservation that finishes it
    /// ([`RenameReservation`]). It answers `None` at once where the revision
    /// read is odd (a publication was reserved when planning read it), and
    /// `None` where the revision is no longer the one read: a reservation
    /// held now or finished since, a change of the log, or a rebuild's
    /// clear. It takes no lock and never waits, so it never waits behind a
    /// record's persistence or a clear made under the log's mutex.
    pub fn stands(&self) -> Option<RenameReservation> {
        if !self.revision.is_multiple_of(2) {
            return None;
        }
        self.log_revision
            .compare_exchange(
                self.revision,
                self.revision + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .ok()?;
        Some(RenameReservation {
            log_revision: Arc::clone(&self.log_revision),
        })
    }

    /// The notes to visit once the move's renames are recorded
    /// ([`RewriteTarget`]). `renamed` holds the plans whose renames answered
    /// true, as [`Workspace::record_renames`] took them, each matched to its
    /// planned item by its source and destination. A candidate counts as a
    /// moved file only where its item renamed: one planning reached only as
    /// the moved file of items that did not rename is left out, and one that
    /// is also a backlink or a destination stays at its old path. Each
    /// target's path is its path at planning taken through the pairs of the
    /// items that renamed, looked up exactly, never through an item that did
    /// not; one that is then not a note the graph indexes (`.md`, `.txt`) is
    /// left out. The answer is sorted by path, each path once: where two
    /// candidates come to one path the moved file of an item that renamed is
    /// kept, else the first by path at planning. A target is live where the
    /// caller's live check took its candidate at planning and none of the
    /// candidate's items renamed, a moved file of items that did not rename
    /// among them: the move removed no session at its path, and its visit
    /// compares the session the caller captured, so a pin or a record
    /// planning took of it is let go. A moved file of an item that renamed
    /// is never live, since the move removed the session at its old path.
    /// Any other target takes its candidate's identity, its pin included,
    /// and a candidate left out lets its pin go; a record
    /// [`reopen_after_record`](Self::reopen_after_record) did not reopen is
    /// unpinned. It reads and writes no file.
    pub fn project(self, renamed: &[&RenamePlan]) -> Vec<RewriteTarget> {
        let (item_renamed, moves) = renamed_moves(&self.items, renamed);
        let mut targets: Vec<(bool, RewriteTarget)> = Vec::new();
        for candidate in self.candidates {
            let moved_here = candidate.moved.iter().any(|&item| item_renamed[item]);
            if !(candidate.backlink || candidate.destination || moved_here) {
                continue;
            }
            let path = moved_path(&moves, &candidate.now).to_owned();
            if !fs_ops::is_indexable_text(&path) {
                continue;
            }
            // Live where the check took it and none of its items renamed: a
            // moved file of an item that did not rename kept its session,
            // which its visit compares.
            let live = !moved_here && candidate.had_live;
            let identity = match candidate.identity {
                // A live target holds no pin: a pin or a record planning took
                // of a moved file is let go with the candidate.
                _ if live => Identity::Live,
                Identity::Recorded(_) => Identity::Unpinned,
                identity => identity,
            };
            let target = RewriteTarget {
                path,
                planned_at: candidate.now,
                live,
                identity,
            };
            targets.push((moved_here, target));
        }
        targets.sort_by(|(a_moved, a), (b_moved, b)| {
            a.path
                .cmp(&b.path)
                .then_with(|| b_moved.cmp(a_moved))
                .then_with(|| a.planned_at.cmp(&b.planned_at))
        });
        targets.dedup_by(|(_, later), (_, kept)| later.path == kept.path);
        targets.into_iter().map(|(_, target)| target).collect()
    }

    /// Reopen each candidate planning recorded in place of pinning it, in
    /// the order of the planned paths, and keep the reopened handle as its
    /// identity pin where it is still the file planning read. Planning
    /// records a file only on the Windows folder path: a file a folder item
    /// of the move holds, on Windows alone, since only there a handle open
    /// inside a folder refuses the folder's rename. It read the file through
    /// one handle opened for reading without following a link, kept the
    /// identity read from that handle (node, length, modification time and
    /// change time) and the length and SHA-256 of the bytes read through it,
    /// and dropped the handle. The caller runs this once
    /// [`Workspace::record_renames`] has returned for the renames that
    /// answered true, still under the move's share and fences and within
    /// its cutoff, `renamed` holding those plans as
    /// [`project`](Self::project) takes them; on any other platform than
    /// Windows, where no test seam selects the Windows folder path, planning
    /// records nothing and this has nothing to do.
    ///
    /// Each record is opened again, the same way, at its path at planning
    /// taken through the pairs of the items in `renamed`, matched to them as
    /// `project` matches them: its new name where its item renamed, its old
    /// name otherwise, never its planned destination, which another writer
    /// may hold. The handle becomes the candidate's pin only where the
    /// identity read from it equals the record's in all four fields and at
    /// most the record's length + 1 bytes read through it are exactly that
    /// length with that SHA-256. Anything else (another file at the name, a
    /// change time that cannot be read, a field that differs, other bytes, an
    /// open or a read that fails) leaves the candidate unpinned, and its
    /// visit refuses it. `cancelled` is asked before each record and before
    /// each chunk read; once it answers yes, that record and every later one
    /// are left unpinned, with no error, since the renames stand by then. It
    /// never fails and touches no other candidate.
    pub fn reopen_after_record(
        &mut self,
        workspace: &Workspace,
        renamed: &[&RenamePlan],
        cancelled: &dyn Fn() -> bool,
    ) {
        let (_, moves) = renamed_moves(&self.items, renamed);
        let stopped = std::cell::Cell::new(false);
        let stop = || {
            if !stopped.get() && cancelled() {
                stopped.set(true);
            }
            stopped.get()
        };
        for candidate in &mut self.candidates {
            let Identity::Recorded(record) = candidate.identity else {
                continue;
            };
            candidate.identity = Identity::Unpinned;
            if stop() {
                continue;
            }
            let name = moved_path(&moves, &candidate.now);
            let pin = workspace
                .open_folder_of(name)
                .and_then(|(folder, leaf)| {
                    crate::file_identity::reopen(&folder, &leaf, &record, &stop)
                })
                .and_then(|judgment| IdentityPin::hold(workspace, judgment));
            if let Some(pin) = pin {
                candidate.identity = Identity::Pinned(pin);
            }
        }
    }
}

#[cfg(test)]
impl RewritePreview {
    /// Each candidate's path at planning, its planned path and whether it is
    /// live, in its order.
    fn listed(&self) -> Vec<(String, String, bool)> {
        let planned = pair_moves(&self.items);
        self.candidates
            .iter()
            .map(|candidate| {
                let path = moved_path(&planned, &candidate.now).to_owned();
                (candidate.now.clone(), path, candidate.live)
            })
            .collect()
    }
}

/// A publication into the rename log, reserved by
/// [`RewritePreview::stands`]: while it lives the log's revision is odd, so
/// no other planning stands and a full rebuild keeps the log. Dropping it
/// finishes the reservation, moving the revision to the next even one. The
/// caller drops it once [`Workspace::record_renames`] has returned for the
/// move, or once the move has renamed nothing; a refusal, a rollback or a
/// panic that drops it finishes it as well, so none leaves it held. It
/// takes no lock.
#[derive(Debug)]
#[must_use]
pub struct RenameReservation {
    log_revision: Arc<std::sync::atomic::AtomicU64>,
}

impl Drop for RenameReservation {
    fn drop(&mut self) {
        let found = self.log_revision.fetch_add(1, Ordering::AcqRel);
        debug_assert!(
            !found.is_multiple_of(2),
            "a rename reservation was finished at the even revision {found}"
        );
    }
}

/// A note a move's link rewrite visits ([`RewritePreview::project`]), with
/// the identity planning took of it: live (the caller compares the session
/// it captured at planning), pinned (a handle of the file planning found at
/// its path held open, whose node [`pin_node`](Self::pin_node) answers), or
/// neither, which holds nothing to compare with: no regular file at its
/// path at planning, no pin within the allowance, a look that failed, a
/// record the reopen refused, or a pin let go. A moved file whose item
/// renamed is never live, and its pin is the file planning judged at its
/// old path, which keeps its node across the rename, or on the Windows
/// folder path the handle [`RewritePreview::reopen_after_record`] opened;
/// one whose items did not rename is live where the caller's live check
/// took it, since its session stayed at its path. The pin's handle stays
/// open until [`let_go_pin`](Self::let_go_pin) or the target's drop.
#[derive(Debug)]
pub struct RewriteTarget {
    path: String,
    planned_at: String,
    live: bool,
    identity: Identity,
}

impl RewriteTarget {
    /// Its path once the move's recorded renames have renamed, spelled as
    /// the rename log spells paths.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Its path when the move was planned: the path the caller's live check
    /// was asked about, by which a snapshot of live sessions taken then is
    /// keyed.
    pub fn planned_at(&self) -> &str {
        &self.planned_at
    }

    /// Whether the caller's live check took it at planning; a file the
    /// move's recorded renames moved never is.
    pub fn is_live(&self) -> bool {
        self.live
    }

    /// The node of the file planning judged at
    /// [`planned_at`](Self::planned_at), while the target holds its identity
    /// pin ([`FileNode`](crate::FileNode)): the visit's own judgment of
    /// [`path`](Self::path) is the file planning judged only where it
    /// answers this node, and any other file there holds nothing planning
    /// saw. `None` for a live target, and for one that holds nothing to
    /// compare with: planning found no regular file at its path, the
    /// allowance had run out, its look failed, the reopen refused its
    /// record, or its pin was let go.
    pub fn pin_node(&self) -> Option<crate::FileNode> {
        match &self.identity {
            Identity::Pinned(pin) => Some(pin.judgment.node()),
            Identity::Live | Identity::Recorded(_) | Identity::Unpinned => None,
        }
    }

    /// Let the identity pin go, closing its handle: once the visit has
    /// compared its own judgment with it, the pin keeps nothing the visit
    /// needs. [`pin_node`](Self::pin_node) answers `None` after, and the
    /// target, not live, holds nothing to compare with. A target that holds
    /// no pin is left as it is.
    pub fn let_go_pin(&mut self) {
        if matches!(self.identity, Identity::Pinned(_)) {
            self.identity = Identity::Unpinned;
        }
    }
}

/// Result of `Workspace::copy`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CopyOutcome {
    /// Every destination path created by the copy (workspace-rooted POSIX),
    /// sorted lexicographically. One entry for a file copy; one per
    /// copied regular-file descendant for a subtree copy.
    pub created: Vec<String>,
}

/// What `Workspace::reconcile` did.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReconcileReport {
    /// Files whose graph + index were refreshed because they were
    /// new on disk or had a different mtime than the graph row.
    /// Sorted by path.
    pub upserted: Vec<String>,
    /// Files dropped from graph + index because they no longer
    /// exist on disk. Sorted by path.
    pub forgotten: Vec<String>,
    /// Files that matched the graph and were skipped. Cardinality
    /// only; the path list would dwarf the diff on large workspaces.
    pub unchanged: usize,
    /// Files the pass could not read, so they appear in neither
    /// `upserted` nor `unchanged` and the counts do not add up to the
    /// walk. A file that is not valid UTF-8, a file the process
    /// cannot open, or one removed between the walk and the index.
    /// A `.txt` that does not decode is listed by the pass that
    /// records it and counted as unchanged by later passes.
    /// Sorted by path; each one is also logged at warn with the
    /// underlying error.
    pub failed: Vec<String>,
}

/// Paths attempted by a subtree forget, together with its mutation outcome.
/// A failure can follow a graph commit, so callers invalidating graph views
/// must retain the attempted paths even when `outcome` is an error.
#[derive(Debug)]
pub struct ForgetSubtreeOutcome {
    /// Sorted, deduplicated workspace-relative file paths whose forget began.
    pub paths: Vec<String>,
    /// The first per-file failure, or success after every known path.
    pub outcome: Result<()>,
}

/// Monotonic tag for recovery and policy-convergence work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkspaceGeneration(u64);

impl WorkspaceGeneration {
    /// The generation before any recovery was requested.
    pub const INITIAL: Self = Self(0);

    /// The raw counter value.
    pub fn get(self) -> u64 {
        self.0
    }

    fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

/// Recovery work ordered by dominance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    Replay,
    Reconcile,
    FullRebuild,
}

/// One immutable unit of recovery work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryPass {
    pub generation: WorkspaceGeneration,
    pub action: RecoveryAction,
}

/// How [`Workspace::finish_recovery`] ends the active pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryOutcome {
    /// The pass action succeeded. While a persisted-report refresh is owed,
    /// `finish_recovery` treats this as [`RecoveryOutcome::Retry`], so it
    /// completes a generation only once no refresh is owed.
    Complete,
    /// Complete the pass's generation although the persisted-report refresh
    /// is still owed.
    ///
    /// This is the only outcome that completes a generation past an owed
    /// refresh. It is for a claimant whose pass action succeeded, whose own
    /// [`Workspace::refresh_persisted_report_if_owed`] calls failed, and which
    /// bounds how often it retries them. Once nothing else is pending the
    /// workspace reports ready over a stale persisted report. The obligation
    /// is not cleared: the sender still owes the refresh and must call it again
    /// on the passes it claims later, and until one succeeds every
    /// `Complete`, from any claimant, keeps being requeued.
    CompleteWithReportRefreshOwed,
    /// The pass action failed in a way running the same pass again cannot
    /// change, such as a listing over its cap: complete the pass's generation
    /// without requeueing it, so readiness reads ready rather than recovering
    /// toward a pass that fails each time it runs. An owed persisted-report
    /// refresh stays owed. The next pass a trigger requests runs the action
    /// again.
    Failed,
    /// Requeue the pass, merged into any pass requested meanwhile, and wake the
    /// installed recovery driver.
    Retry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PersistedReportRefresh {
    Settled,
    Owed,
    Refreshing,
    /// A refresh is running and a watcher loss arrived after it was claimed.
    /// Its scan may predate the lost events, so it settles nothing.
    RefreshingOwedAgain,
}

/// Owe a rescan of the report, because a watcher loss left rows the warm
/// index cannot tell apart from current ones.
pub(crate) fn owe_persisted_report_refresh(state: &std::sync::Mutex<PersistedReportRefresh>) {
    let mut state = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *state = match *state {
        PersistedReportRefresh::Settled | PersistedReportRefresh::Owed => {
            PersistedReportRefresh::Owed
        }
        PersistedReportRefresh::Refreshing | PersistedReportRefresh::RefreshingOwedAgain => {
            PersistedReportRefresh::RefreshingOwedAgain
        }
    };
}

struct PersistedReportRefreshGuard<'a> {
    state: &'a std::sync::Mutex<PersistedReportRefresh>,
    settled: bool,
}

impl Drop for PersistedReportRefreshGuard<'_> {
    fn drop(&mut self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *state = if self.settled && *state == PersistedReportRefresh::Refreshing {
            PersistedReportRefresh::Settled
        } else {
            PersistedReportRefresh::Owed
        };
    }
}

/// Executes the recovery passes a workspace parks.
///
/// A parked pass carries no worker of its own. The startup worker drains the
/// plan the workspace was opened with and then exits, and every other executor
/// is driven from outside this crate, so a pass requested afterwards is claimed
/// only if something is listening. Whoever owns that claim installs itself
/// through [`Workspace::set_recovery_driver`] and uninstalls itself through
/// [`Workspace::clear_recovery_driver`] when it stops; a workspace with no
/// driver, or only a closed one, reports its unclaimed passes through
/// [`Workspace::recovery_is_unowned`] instead of parking on them silently.
pub trait RecoveryDriver: Send + Sync {
    /// Announce that a pass is pending and `generation` must be reached.
    ///
    /// Called from the write paths that park passes, so it must not block or
    /// re-enter the workspace.
    fn wake(&self, generation: WorkspaceGeneration);

    /// True once this driver can no longer claim a pass, such as when the
    /// executor its wakes reach has stopped. A closed driver counts as no
    /// driver, so a pass it would have claimed reads as unowned. The same
    /// rule as [`wake`](Self::wake) applies: it must not block or re-enter
    /// the workspace.
    fn is_closed(&self) -> bool {
        false
    }
}

/// Point-in-time state of the workspace recovery coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryStatus {
    /// The newest generation recovery has been asked to reach.
    pub generation: WorkspaceGeneration,
    /// The newest generation a finished pass reached.
    pub completed_generation: WorkspaceGeneration,
    /// The pass running now, if any.
    pub active: Option<RecoveryPass>,
    /// The pass queued behind it, if any.
    pub pending: Option<RecoveryPass>,
}

impl RecoveryStatus {
    /// Ready when no pass is active or pending and the completed generation
    /// has caught up with the requested one.
    pub fn is_ready(self) -> bool {
        self.active.is_none()
            && self.pending.is_none()
            && self.completed_generation >= self.generation
    }

    /// The action of the pending pass, else of the active one.
    pub fn required_action(self) -> Option<RecoveryAction> {
        self.pending.or(self.active).map(|pass| pass.action)
    }

    fn ready() -> Self {
        Self {
            generation: WorkspaceGeneration::INITIAL,
            completed_generation: WorkspaceGeneration::INITIAL,
            active: None,
            pending: None,
        }
    }

    fn seeded(action: RecoveryAction) -> Self {
        let generation = WorkspaceGeneration::INITIAL.next();
        Self {
            generation,
            completed_generation: WorkspaceGeneration::INITIAL,
            active: None,
            pending: Some(RecoveryPass { generation, action }),
        }
    }
}

/// Consumer-facing readiness projection for server, desktop, and CLI.
///
/// This is copied from one recovery-coordinator snapshot and carries no
/// synchronization primitive or worker handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WorkspaceReadiness {
    Ready {
        generation: WorkspaceGeneration,
    },
    Recovering {
        generation: WorkspaceGeneration,
        completed_generation: WorkspaceGeneration,
        required_action: Option<RecoveryAction>,
        active_generation: Option<WorkspaceGeneration>,
        pending_generation: Option<WorkspaceGeneration>,
    },
}

impl WorkspaceReadiness {
    /// Whether the workspace is `Ready`.
    pub fn is_ready(self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

impl Default for WorkspaceReadiness {
    fn default() -> Self {
        Self::Ready {
            generation: WorkspaceGeneration::INITIAL,
        }
    }
}

impl From<RecoveryStatus> for WorkspaceReadiness {
    fn from(status: RecoveryStatus) -> Self {
        if status.is_ready() {
            Self::Ready {
                generation: status.generation,
            }
        } else {
            Self::Recovering {
                generation: status.generation,
                completed_generation: status.completed_generation,
                required_action: status.required_action(),
                active_generation: status.active.map(|pass| pass.generation),
                pending_generation: status.pending.map(|pass| pass.generation),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PersistedStateReadiness {
    Cold,
    Populated,
    Inconsistent,
}

/// Metadata-only startup work derived before `Workspace::open` returns.
///
/// The plan contains no filesystem walk result. It is built from durable
/// recovery markers, the pending-write journal, graph state readiness, the
/// generated scope, and whether a persisted report needs loading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecoveryPlan {
    generation: WorkspaceGeneration,
    replay_pending_writes: bool,
    action: Option<RecoveryAction>,
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct RecoveryObservation {
    pub(crate) events: std::collections::VecDeque<String>,
    pub(crate) last_result: Option<String>,
    pub(crate) last_error: Option<String>,
}

#[cfg(test)]
impl RecoveryObservation {
    fn new(plan: String) -> Self {
        Self {
            events: std::collections::VecDeque::from([plan]),
            last_result: None,
            last_error: None,
        }
    }

    fn record(&mut self, event: String) {
        if self.events.len() == 24 {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }
}

#[cfg(test)]
struct RecoveryWorkerExit<'a>(&'a Workspace);

#[cfg(test)]
impl Drop for RecoveryWorkerExit<'_> {
    fn drop(&mut self) {
        self.0.observe_recovery(format!(
            "worker exit panicking={}",
            std::thread::panicking()
        ));
    }
}

impl RecoveryPlan {
    fn derive(
        needs_rebuild: bool,
        replay_pending_writes: bool,
        readiness: PersistedStateReadiness,
        refresh_report: bool,
    ) -> (RecoveryStatus, Self) {
        let action = if needs_rebuild || readiness == PersistedStateReadiness::Inconsistent {
            Some(RecoveryAction::FullRebuild)
        } else if replay_pending_writes {
            Some(RecoveryAction::Replay)
        } else if readiness == PersistedStateReadiness::Populated || refresh_report {
            Some(RecoveryAction::Reconcile)
        } else {
            None
        };
        let recovery = action
            .map(RecoveryStatus::seeded)
            .unwrap_or_else(RecoveryStatus::ready);
        (
            recovery,
            Self {
                generation: recovery.generation,
                replay_pending_writes,
                action,
            },
        )
    }

    fn has_work(self) -> bool {
        self.replay_pending_writes || self.action.is_some()
    }
}

struct RecoveryWorker {
    stop: Arc<AtomicBool>,
    worker: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl RecoveryWorker {
    fn new() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            worker: std::sync::Mutex::new(None),
        }
    }

    fn start(&self, workspace: std::sync::Weak<Workspace>, plan: RecoveryPlan) -> Result<()> {
        if !plan.has_work() {
            return Ok(());
        }
        let stop = Arc::clone(&self.stop);
        let worker = std::thread::Builder::new()
            .name("chan-workspace-recovery".to_string())
            .spawn(move || run_open_recovery(workspace, plan, &stop))
            .map_err(|error| {
                ChanError::io_with_context(error, "spawn workspace recovery worker")
            })?;
        *self.worker.lock().unwrap() = Some(worker);
        Ok(())
    }

    /// True while the startup worker thread is still alive. A pending pass is
    /// unowned only once this is false: until then the worker is the claimant.
    fn is_running(&self) -> bool {
        self.worker
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
    }

    fn stop_and_join(&self) {
        self.stop.store(true, Ordering::Release);
        self.join();
    }

    fn join(&self) {
        let Some(worker) = self.worker.lock().unwrap().take() else {
            return;
        };
        if worker.thread().id() == std::thread::current().id() {
            return;
        }
        if worker.join().is_err() {
            tracing::warn!("workspace recovery worker panicked");
        }
    }
}

impl Drop for RecoveryWorker {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// One-shot steps inside [`Workspace::remove_if_empty`], for a test that
/// plays another program writing at a point the removal cannot be paused at
/// from outside.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`. A hook is keyed by the file's path under the
/// workspace's root ([`Workspace::root`]) and the step, runs once, when a
/// removal of that file reaches the step, and the guard [`at`] returns
/// removes a hook no removal ran.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod empty_removal_hooks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    /// Where in the removal a hook runs.
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub enum Step {
        /// After the look that found an empty file, before the move aside.
        Looked,
        /// After the move aside, before the moved file is judged.
        MovedAside,
        /// After a file found filled went back to its name, or beside it,
        /// before the removal answers.
        PutBack,
    }

    type Key = (PathBuf, Step);
    type Hook = Box<dyn FnOnce() + Send>;
    static HOOKS: LazyLock<Mutex<HashMap<Key, Hook>>> = LazyLock::new(Default::default);

    /// Removes its hook if no removal ran it.
    pub struct HookGuard(Key);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            HOOKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `hook` once when a removal of the file at `path` reaches `step`.
    pub fn at(path: &Path, step: Step, hook: impl FnOnce() + Send + 'static) -> HookGuard {
        let key = (path.to_path_buf(), step);
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), Box::new(hook));
        HookGuard(key)
    }

    pub(super) fn run(path: &Path, step: Step) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(path.to_path_buf(), step));
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// A test's step inside a compare-and-swap text write
/// ([`Workspace::write_text_if_unchanged`]), after the write's every look at
/// the file and before the rename that publishes it, so the test can put a
/// file at the path in between.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`. A hook is keyed by the file's path under the
/// workspace's root ([`Workspace::root`]), runs once, in the next such write
/// of that file, and the guard [`before_publish`] returns removes a hook no
/// write ran.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod cas_write_hooks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    type Hook = Box<dyn FnOnce() + Send>;
    static HOOKS: LazyLock<Mutex<HashMap<PathBuf, Hook>>> = LazyLock::new(Default::default);

    /// Removes its hook if no write ran it.
    pub struct HookGuard(PathBuf);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            HOOKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `hook` once in the next compare-and-swap write of the file at
    /// `path`, just before its rename.
    pub fn before_publish(path: &Path, hook: impl FnOnce() + Send + 'static) -> HookGuard {
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.to_path_buf(), Box::new(hook));
        HookGuard(path.to_path_buf())
    }

    pub(crate) fn run(path: &Path) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(path);
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// A test's step inside the create of an empty file into an existing folder
/// ([`Workspace::create_file_in_existing`]), just after its exclusive create
/// made the file and before the root's last check, so the test can move the
/// root away in between.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`. A hook is keyed by the file's path under the
/// workspace's root ([`Workspace::root`]), runs once, in the next such
/// create of that file, on the thread that makes the create, and the guard
/// [`after_claim`] returns removes a hook no create ran.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod empty_create_hooks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    type Hook = Box<dyn FnOnce() + Send>;
    static HOOKS: LazyLock<Mutex<HashMap<PathBuf, Hook>>> = LazyLock::new(Default::default);

    /// Removes its hook if no create ran it.
    pub struct HookGuard(PathBuf);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            HOOKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `hook` once in the next create of an empty file at `path` into
    /// an existing folder, just after its exclusive create made the file.
    pub fn after_claim(path: &Path, hook: impl FnOnce() + Send + 'static) -> HookGuard {
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.to_path_buf(), Box::new(hook));
        HookGuard(path.to_path_buf())
    }

    pub(crate) fn run(path: &Path) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(path);
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// One-shot faults at the pending-write journal's persistence boundary.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`, like the startup-recovery pause. A fault is keyed
/// by the workspace's graph directory, the workspace-relative path and the
/// journal operation, so tests over separate workspaces do not interfere.
/// The next journal write for that key fails with the armed error kind
/// before the journal is persisted, the shape a refused or vanished journal
/// directory gives; the guard `fail_next` returns removes a fault no write
/// consumed.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod journal_test_hooks {
    use super::{ChanError, PendingOp, Result, Workspace};
    use std::collections::HashMap;
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub enum Operation {
        Index,
        Forget,
    }

    type Key = (PathBuf, String, Operation);
    static FAULTS: LazyLock<Mutex<HashMap<Key, ErrorKind>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    pub struct FaultGuard(Key);

    impl Drop for FaultGuard {
        fn drop(&mut self) {
            FAULTS.lock().unwrap().remove(&self.0);
        }
    }

    pub fn fail_next(
        workspace: &Workspace,
        rel: &str,
        operation: Operation,
        kind: ErrorKind,
    ) -> FaultGuard {
        let key = (workspace.paths.graph_dir.clone(), rel.to_owned(), operation);
        assert!(FAULTS.lock().unwrap().insert(key.clone(), kind).is_none());
        FaultGuard(key)
    }

    pub(super) fn before_record(graph_dir: &Path, rel: &str, op: PendingOp) -> Result<()> {
        let operation = match op {
            PendingOp::Index => Operation::Index,
            PendingOp::Forget => Operation::Forget,
        };
        let fault =
            FAULTS
                .lock()
                .unwrap()
                .remove(&(graph_dir.to_path_buf(), rel.to_owned(), operation));
        match fault {
            Some(kind) => Err(ChanError::from(std::io::Error::new(
                kind,
                "injected journal write failure",
            ))),
            None => Ok(()),
        }
    }
}

#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod subtree_test_hooks {
    use super::{ChanError, Result, Workspace};
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::{LazyLock, Mutex};

    static LISTING_FAILURES: LazyLock<Mutex<HashSet<PathBuf>>> =
        LazyLock::new(|| Mutex::new(HashSet::new()));

    pub struct ListingFault(PathBuf);

    impl Drop for ListingFault {
        fn drop(&mut self) {
            LISTING_FAILURES.lock().unwrap().remove(&self.0);
        }
    }

    pub fn fail_next_listing(workspace: &Workspace) -> ListingFault {
        let path = workspace.paths.graph_dir.clone();
        assert!(LISTING_FAILURES.lock().unwrap().insert(path.clone()));
        ListingFault(path)
    }

    pub(super) fn before_listing(workspace: &Workspace) -> Result<()> {
        if LISTING_FAILURES
            .lock()
            .unwrap()
            .remove(&workspace.paths.graph_dir)
        {
            return Err(ChanError::from(std::io::Error::other(
                "injected subtree listing failure",
            )));
        }
        Ok(())
    }
}

/// Lowered bounds on the full rebuild's listing and on the scoped
/// whole-tree walk, so a test can cross either with a few files instead of
/// half a million, and counts of the walks of a workspace's files built and
/// of the reads a [`super::ListedFiles`] makes.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`. A bound or a count is keyed by the workspace's
/// graph directory, or a walk by the directory it starts from, so tests
/// over separate workspaces do not interfere. A bound holds until the guard
/// `lower` or `lower_tree_walk` returns is dropped.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod listing_limit_test_hooks {
    use super::Workspace;
    use std::collections::{BTreeMap, HashMap};
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    type Limits = LazyLock<Mutex<HashMap<PathBuf, usize>>>;

    static REBUILD_LIMITS: Limits = LazyLock::new(|| Mutex::new(HashMap::new()));
    static TREE_WALK_LIMITS: Limits = LazyLock::new(|| Mutex::new(HashMap::new()));

    pub struct LimitGuard(&'static Limits, PathBuf);

    impl Drop for LimitGuard {
        fn drop(&mut self) {
            self.0.lock().unwrap().remove(&self.1);
        }
    }

    pub fn lower(workspace: &Workspace, limit: usize) -> LimitGuard {
        lower_in(&REBUILD_LIMITS, workspace, limit)
    }

    /// Lower the bound of [`Workspace::list_tree_filtered_unified`], the
    /// walk the graph and the search catalog read, and not the rebuild's.
    pub fn lower_tree_walk(workspace: &Workspace, limit: usize) -> LimitGuard {
        lower_in(&TREE_WALK_LIMITS, workspace, limit)
    }

    fn lower_in(limits: &'static Limits, workspace: &Workspace, limit: usize) -> LimitGuard {
        let key = workspace.paths.graph_dir.clone();
        assert!(limits.lock().unwrap().insert(key.clone(), limit).is_none());
        LimitGuard(limits, key)
    }

    pub(super) fn rebuild_listing_limit(workspace: &Workspace) -> usize {
        limit_in(&REBUILD_LIMITS, workspace)
    }

    pub(super) fn tree_walk_limit(workspace: &Workspace) -> usize {
        limit_in(&TREE_WALK_LIMITS, workspace)
    }

    static WALKS_BUILT: LazyLock<Mutex<HashMap<PathBuf, usize>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    /// How many recursive walks of `workspace`'s files this crate has built,
    /// per directory each starts from, spelled relative to the root (`""`
    /// for the root itself). Each is counted where its walker is built,
    /// whether or not it is then iterated: the listings and the index's
    /// walks (`fs_ops`' scoped, filtered and unfiltered walkers, whole-tree
    /// and subtree), the file browser's spine walk and the report's scan.
    /// The trash's fsync pass and the index directory's wipe walk other
    /// trees and are not counted.
    pub fn walks_built(workspace: &Workspace) -> BTreeMap<String, usize> {
        let root = workspace.root();
        WALKS_BUILT
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(start, count)| {
                let rel = start.strip_prefix(root).ok()?;
                Some((crate::fs_ops::rel_path_text(rel), *count))
            })
            .collect()
    }

    pub(crate) fn record_walk_built(start: &Path) {
        *WALKS_BUILT
            .lock()
            .unwrap()
            .entry(start.to_path_buf())
            .or_default() += 1;
    }

    type PathReads = HashMap<PathBuf, BTreeMap<String, usize>>;

    static LISTED_FILE_READS: LazyLock<Mutex<PathReads>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    /// How many times a [`super::ListedFiles`] of `workspace` has read each
    /// path from the disk, a path it was asked about or a directory above
    /// one, each counted as its lstat is made.
    pub fn listed_file_reads(workspace: &Workspace) -> BTreeMap<String, usize> {
        LISTED_FILE_READS
            .lock()
            .unwrap()
            .get(&workspace.paths.graph_dir)
            .cloned()
            .unwrap_or_default()
    }

    pub(super) fn record_listed_file_read(key: &Path, rel: &str) {
        record_path_read(&LISTED_FILE_READS, key, rel);
    }

    static LISTED_FILE_LISTINGS: LazyLock<Mutex<PathReads>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    /// How many times a [`super::ListedFiles`] of `workspace` has listed each
    /// directory, `""` for the root, each counted as its listing is read.
    pub fn listed_file_listings(workspace: &Workspace) -> BTreeMap<String, usize> {
        LISTED_FILE_LISTINGS
            .lock()
            .unwrap()
            .get(&workspace.paths.graph_dir)
            .cloned()
            .unwrap_or_default()
    }

    pub(super) fn record_listed_file_listing(key: &Path, dir: &str) {
        record_path_read(&LISTED_FILE_LISTINGS, key, dir);
    }

    fn record_path_read(reads: &Mutex<PathReads>, key: &Path, rel: &str) {
        *reads
            .lock()
            .unwrap()
            .entry(key.to_path_buf())
            .or_default()
            .entry(rel.to_owned())
            .or_default() += 1;
    }

    fn limit_in(limits: &Limits, workspace: &Workspace) -> usize {
        limits
            .lock()
            .unwrap()
            .get(&workspace.paths.graph_dir)
            .copied()
            .unwrap_or(crate::fs_ops::LIST_TREE_LIMIT)
    }
}

/// One-shot steps inside a full rebuild ([`Workspace::reindex`] and its
/// variants), for a test that changes or reads the rename log at a point
/// the rebuild cannot be paused at from outside: once its graph is
/// installed, and once it has passed its clear of the rename log, still
/// holding `write_serial`.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`. A hook is keyed by the workspace's graph directory
/// and the step, runs once, on the rebuild's own thread, when a rebuild of
/// that workspace reaches the step, and the guard [`at`] returns removes a
/// hook no rebuild ran.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod rebuild_hooks {
    use super::Workspace;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{LazyLock, Mutex, PoisonError};

    /// Where in the rebuild a hook runs.
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub enum Step {
        /// After the rebuilt graph is installed, before the search build.
        AfterGraph,
        /// After the clear of the rename log, made or kept, before the
        /// rebuild completes, `write_serial` still held.
        AfterClear,
    }

    type Key = (PathBuf, Step);
    type Hook = Box<dyn FnOnce() + Send>;
    static HOOKS: LazyLock<Mutex<HashMap<Key, Hook>>> = LazyLock::new(Default::default);

    /// Removes its hook if no rebuild ran it.
    pub struct HookGuard(Key);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            HOOKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `hook` once when a full rebuild of `workspace` reaches `step`.
    pub fn at(
        workspace: &Workspace,
        step: Step,
        hook: impl FnOnce() + Send + 'static,
    ) -> HookGuard {
        let key = (workspace.paths.graph_dir.clone(), step);
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), Box::new(hook));
        HookGuard(key)
    }

    pub(super) fn run(workspace: &Workspace, step: Step) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(workspace.paths.graph_dir.clone(), step));
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// Test steps inside the planning of a move's link rewrite
/// ([`Workspace::preview_rewrite`]): a one-shot hook after its graph batches
/// and before its read transaction ends, handed that transaction's snapshot,
/// and a fault that fails each of its graph batches before its query.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`. Both are keyed by the workspace's graph directory. A
/// hook runs once, on the planning's own thread, in the next planning of
/// that workspace that reads the graph, and the guard [`after_batches`]
/// returns removes a hook no planning ran; a fault holds while the guard
/// [`fail_graph`] returns lives. [`allowance_reads`] counts the plannings of
/// a workspace that took their pin allowance, kept by graph directory too.
/// [`graph_checkouts`] counts those that reached their graph checkout, kept
/// the same way.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod rewrite_preview_hooks {
    use super::Workspace;
    use crate::error::{ChanError, Result};
    use crate::graph::GraphSnapshot;
    use std::collections::{HashMap, HashSet};
    use std::path::PathBuf;
    use std::sync::{LazyLock, Mutex, PoisonError};

    type Hook = Box<dyn FnOnce(&GraphSnapshot<'_>) + Send>;
    type Counts = LazyLock<Mutex<HashMap<PathBuf, usize>>>;
    static HOOKS: LazyLock<Mutex<HashMap<PathBuf, Hook>>> = LazyLock::new(Default::default);
    static FAULTS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);
    static ALLOWANCE_READS: Counts = LazyLock::new(Default::default);
    static CHECKOUTS: Counts = LazyLock::new(Default::default);

    /// Removes its hook if no planning ran it.
    pub struct HookGuard(PathBuf);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            HOOKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Lifts its fault.
    pub struct FaultGuard(PathBuf);

    impl Drop for FaultGuard {
        fn drop(&mut self) {
            FAULTS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `hook` once in the next planning of `workspace` that reads the
    /// graph, after its last batch and inside its read transaction, handed
    /// the snapshot its batches read.
    pub fn after_batches(
        workspace: &Workspace,
        hook: impl FnOnce(&GraphSnapshot<'_>) + Send + 'static,
    ) -> HookGuard {
        let key = workspace.paths.graph_dir.clone();
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), Box::new(hook));
        HookGuard(key)
    }

    /// Fail every graph batch of every planning of `workspace` with
    /// [`ChanError::Graph`] before its query, while the guard lives.
    pub fn fail_graph(workspace: &Workspace) -> FaultGuard {
        let key = workspace.paths.graph_dir.clone();
        FAULTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone());
        FaultGuard(key)
    }

    /// How many plannings of `workspace` took their pin allowance, from a
    /// budget set for it or from the descriptor table.
    pub fn allowance_reads(workspace: &Workspace) -> usize {
        count_in(&ALLOWANCE_READS, workspace)
    }

    pub(super) fn allowance_read(workspace: &Workspace) {
        record_in(&ALLOWANCE_READS, workspace);
    }

    /// How many plannings of `workspace` reached their graph checkout, past
    /// the cancel asked just before it.
    pub fn graph_checkouts(workspace: &Workspace) -> usize {
        count_in(&CHECKOUTS, workspace)
    }

    pub(super) fn checkout(workspace: &Workspace) {
        record_in(&CHECKOUTS, workspace);
    }

    fn count_in(counts: &Counts, workspace: &Workspace) -> usize {
        counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&workspace.paths.graph_dir)
            .copied()
            .unwrap_or(0)
    }

    fn record_in(counts: &Counts, workspace: &Workspace) {
        *counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(workspace.paths.graph_dir.clone())
            .or_default() += 1;
    }

    pub(super) fn before_batch(workspace: &Workspace) -> Result<()> {
        let failed = FAULTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&workspace.paths.graph_dir);
        if failed {
            return Err(ChanError::Graph(
                "injected link planning graph failure".to_string(),
            ));
        }
        Ok(())
    }

    pub(super) fn run(workspace: &Workspace, snapshot: &GraphSnapshot<'_>) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&workspace.paths.graph_dir);
        if let Some(hook) = hook {
            hook(snapshot);
        }
    }
}

/// Test seams of the identity pins a move's link rewrite takes at planning
/// ([`Workspace::preview_rewrite`]): an allowance set in place of the one
/// the descriptor table gives, the count of the pins that are live, a
/// selector of the Windows folder path on any platform, a look at the
/// identity a judgment reads, a simulated reuse of a freed file number, and
/// the wait for a file system's clock to pass a file's times.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`. The allowance, the count and the selector are keyed
/// by the workspace's graph directory: an allowance holds for every
/// planning of that workspace that starts while the guard [`budget`]
/// returns lives, and the selector for every planning that runs while the
/// guard [`windows_folder_path`] returns lives. A reuse is keyed by the
/// file it was armed for, whatever its workspace.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod rewrite_pin_hooks {
    use super::Workspace;
    use crate::error::Result;
    use crate::file_identity::{reuse_hooks, FileId};
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    static BUDGETS: LazyLock<Mutex<HashMap<PathBuf, usize>>> = LazyLock::new(Default::default);
    static SELECTED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

    /// Lifts its allowance.
    pub struct BudgetGuard(PathBuf);

    impl Drop for BudgetGuard {
        fn drop(&mut self) {
            BUDGETS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Make `pins` the allowance of every planning of `workspace` that
    /// starts while the guard lives.
    pub fn budget(workspace: &Workspace, pins: usize) -> BudgetGuard {
        let key = workspace.paths.graph_dir.clone();
        BUDGETS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), pins);
        BudgetGuard(key)
    }

    /// How many identity pins of `workspace` are live: those its previews
    /// and their targets hold, each counted by the file its own handle
    /// holds.
    pub fn live_pins(workspace: &Workspace) -> usize {
        crate::file_identity::pin_hooks::count(&workspace.paths.graph_dir)
    }

    /// The allowance [`budget`] set for `workspace`, if one is set.
    pub(super) fn allowance(workspace: &Workspace) -> Option<usize> {
        BUDGETS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&workspace.paths.graph_dir)
            .copied()
    }

    /// Lifts its selection.
    pub struct SelectorGuard(PathBuf);

    impl Drop for SelectorGuard {
        fn drop(&mut self) {
            SELECTED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Make every planning of `workspace` that runs while the guard lives
    /// take the Windows folder path, whatever the platform: a file a folder
    /// item of the move holds is recorded in place of pinned, for
    /// [`RewritePreview::reopen_after_record`](super::RewritePreview::reopen_after_record).
    pub fn windows_folder_path(workspace: &Workspace) -> SelectorGuard {
        let key = workspace.paths.graph_dir.clone();
        SELECTED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone());
        SelectorGuard(key)
    }

    /// Whether [`windows_folder_path`] selected the Windows folder path for
    /// `workspace`.
    pub(super) fn selected(workspace: &Workspace) -> bool {
        SELECTED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&workspace.paths.graph_dir)
    }

    /// The identity a judgment of a path read ([`identity`]).
    #[derive(Clone, Copy, Debug)]
    pub struct IdentityLook(FileId);

    impl IdentityLook {
        /// Whether `other` read the same node: device and inode on Unix,
        /// volume serial number and file index on Windows.
        pub fn same_node(&self, other: &IdentityLook) -> bool {
            self.0.node() == other.0.node()
        }

        /// The length the look read.
        pub fn size(&self) -> u64 {
            self.0.len()
        }

        /// The modification time the look read: seconds and nanoseconds on
        /// Unix, the `FILETIME` value and 0 on Windows.
        pub fn modified(&self) -> (i64, i64) {
            self.0.modified_mark()
        }

        /// The change time the look read, spelled as
        /// [`modified`](Self::modified) is.
        pub fn changed(&self) -> (i64, i64) {
            self.0.changed_mark()
        }
    }

    /// The identity a judgment of `rel` reads now
    /// ([`Workspace::judge_file`]), as a reuse armed by [`reuse`] answers it.
    pub fn identity(workspace: &Workspace, rel: &str) -> Result<IdentityLook> {
        Ok(IdentityLook(workspace.judge_file(rel)?.id()))
    }

    /// What a simulated reuse of a file number ([`reuse`]) answers in place
    /// of the replacement's own: the moved file's node, its change time, or
    /// both.
    #[derive(Clone, Copy, Debug)]
    pub struct Reuse {
        pub node: bool,
        pub changed: bool,
    }

    /// Disarms its reuse.
    pub struct ReuseGuard {
        _armed: reuse_hooks::ReuseGuard,
    }

    /// Simulate the reuse of `moved`'s file number by the file `replacement`
    /// was taken of, both taken by [`identity`], until the guard drops:
    /// while no live pin holds `moved`'s node, every identity look at that
    /// file, a judgment's, a judged read's and a judged publication's
    /// included, answers `moved`'s node where `how.node` asks, and its
    /// change time where `how.changed` asks, its length and modification
    /// time staying its own.
    pub fn reuse(moved: &IdentityLook, replacement: &IdentityLook, how: Reuse) -> ReuseGuard {
        ReuseGuard {
            _armed: reuse_hooks::arm(moved.0, replacement.0, how.node, how.changed),
        }
    }

    /// Wait until the file system holding `target` stamps a file written
    /// now later than every time it stamped on `target`, its change time
    /// included, as this crate's own tests wait; a clock that does not move
    /// within five seconds panics.
    pub fn wait_until_writes_are_stamped_after(target: &Path) {
        super::wait_until_writes_are_stamped_after(target);
    }
}

#[cfg(any(test, feature = "test-hooks"))]
struct OpenRecoveryPause {
    reached: std::sync::mpsc::SyncSender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(any(test, feature = "test-hooks"))]
static OPEN_RECOVERY_PAUSES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, OpenRecoveryPause>>,
> = std::sync::OnceLock::new();

/// Arm a one-shot barrier before the startup worker claims recovery.
///
/// Compiled for this crate's own tests and for downstream test builds that
/// enable `test-hooks`: chan-server's unit tests link chan-workspace as a
/// normal dependency, so `cfg(test)` alone would not reach them. Pauses are
/// keyed by canonical workspace root, and a second outstanding armer for the
/// same root panics instead of silently replacing the first. The worker also
/// leaves the barrier when stopped, so teardown does not depend on releasing
/// it.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub fn arm_open_recovery_pause_for_test(
    root: std::path::PathBuf,
) -> (
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (reached_tx, reached_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let pauses = OPEN_RECOVERY_PAUSES.get_or_init(Default::default);
    let mut pauses = pauses.lock().unwrap();
    match pauses.entry(root) {
        std::collections::hash_map::Entry::Occupied(entry) => {
            let root = entry.key().display().to_string();
            drop(pauses);
            panic!("open recovery pause already armed for {root}");
        }
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(OpenRecoveryPause {
                reached: reached_tx,
                release: release_rx,
            });
        }
    }
    (reached_rx, release_tx)
}

#[cfg(any(test, feature = "test-hooks"))]
fn open_recovery_pause_for_test(workspace: &Workspace, stop: &AtomicBool) {
    let Some(pauses) = OPEN_RECOVERY_PAUSES.get() else {
        return;
    };
    let pause = pauses.lock().unwrap().remove(workspace.root());
    let Some(pause) = pause else {
        return;
    };
    let _ = pause.reached.send(());
    while !stop.load(Ordering::Acquire) {
        match pause
            .release
            .recv_timeout(std::time::Duration::from_millis(2))
        {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(test)]
struct IndexCommitPause {
    reached: std::sync::mpsc::SyncSender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static INDEX_COMMIT_PAUSES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, IndexCommitPause>>,
> = std::sync::OnceLock::new();

/// How long a barrier waits for its release before giving up on it.
#[cfg(test)]
const INDEX_COMMIT_PAUSE_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);

/// Arm a one-shot barrier inside `index_file_inner`, between its graph
/// commit and its search-index commit.
///
/// Every caller is one of this crate's own unit tests, so `cfg(test)` is the
/// whole gate and the armer needs no wider visibility. Pauses are keyed by
/// canonical workspace root, and a second outstanding armer for the same root
/// panics instead of silently replacing the first. The caller reads the
/// returned receiver to learn that the mutation has reached the barrier, at
/// which point its journal entry is on disk and the graph carries the new
/// row while the index still carries the old chunks. The barrier waits at most
/// `INDEX_COMMIT_PAUSE_BUDGET` for its release and then proceeds, so a caller
/// that never releases it fails on its own assertions rather than hanging.
#[cfg(test)]
pub(crate) fn arm_index_commit_pause_for_test(
    root: std::path::PathBuf,
) -> (
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (reached_tx, reached_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let pauses = INDEX_COMMIT_PAUSES.get_or_init(Default::default);
    let mut pauses = pauses.lock().unwrap();
    match pauses.entry(root) {
        std::collections::hash_map::Entry::Occupied(entry) => {
            let root = entry.key().display().to_string();
            drop(pauses);
            panic!("index commit pause already armed for {root}");
        }
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(IndexCommitPause {
                reached: reached_tx,
                release: release_rx,
            });
        }
    }
    (reached_rx, release_tx)
}

#[cfg(test)]
fn index_commit_pause_for_test(workspace: &Workspace) {
    let Some(pauses) = INDEX_COMMIT_PAUSES.get() else {
        return;
    };
    let pause = pauses.lock().unwrap().remove(workspace.root());
    let Some(pause) = pause else {
        return;
    };
    let _ = pause.reached.send(());
    let _ = pause.release.recv_timeout(INDEX_COMMIT_PAUSE_BUDGET);
}

/// One armed barrier in front of a workspace's index teardown.
#[cfg(test)]
struct IndexTeardownPause {
    reached: std::sync::mpsc::SyncSender<()>,
    release: std::sync::mpsc::Receiver<()>,
    /// Nothing is sent on it: its drop, when the tearing-down thread exits,
    /// is what tells the test the whole workspace is gone.
    exited: std::sync::mpsc::SyncSender<()>,
}

#[cfg(test)]
static INDEX_TEARDOWN_PAUSES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, IndexTeardownPause>>,
> = std::sync::OnceLock::new();

/// How long a teardown waits at its barrier for a release before going on.
#[cfg(test)]
const INDEX_TEARDOWN_PAUSE_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);

#[cfg(test)]
thread_local! {
    static INDEX_TEARDOWN_EXIT: std::cell::RefCell<Option<std::sync::mpsc::SyncSender<()>>> =
        const { std::cell::RefCell::new(None) };
}

/// A field of `Workspace` declared immediately before `index`, so its drop is
/// the last step of a workspace's teardown before the index goes.
///
/// A barrier armed for the workspace's root holds the teardown there: the last
/// handle is gone, the index and everything declared after it still exist.
/// The wait ends when the test releases the barrier, when the test's end of it
/// is dropped (a failed assertion unwinding), or after
/// `INDEX_TEARDOWN_PAUSE_BUDGET`, so no outcome of a test leaves the thread
/// here. This runs inside a drop, possibly while unwinding, so it never
/// panics.
#[cfg(test)]
struct IndexTeardownGate(std::path::PathBuf);

#[cfg(test)]
impl Drop for IndexTeardownGate {
    fn drop(&mut self) {
        let Some(pauses) = INDEX_TEARDOWN_PAUSES.get() else {
            return;
        };
        let pause = pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
        let Some(pause) = pause else {
            return;
        };
        let _ = pause.reached.send(());
        let _ = pause.release.recv_timeout(INDEX_TEARDOWN_PAUSE_BUDGET);
        let _ = INDEX_TEARDOWN_EXIT.try_with(|exit| *exit.borrow_mut() = Some(pause.exited));
    }
}

struct RecoveryExecutionGuard<'a> {
    workspace: &'a Workspace,
    pass: Option<RecoveryPass>,
}

impl RecoveryExecutionGuard<'_> {
    fn complete(mut self) -> Result<()> {
        if let Some(pass) = self.pass {
            self.workspace
                .finish_recovery(pass, RecoveryOutcome::Complete)?;
            self.pass = None;
        }
        Ok(())
    }
}

impl Drop for RecoveryExecutionGuard<'_> {
    fn drop(&mut self) {
        if let Some(pass) = self.pass.take() {
            if let Err(error) = self.workspace.finish_recovery(pass, RecoveryOutcome::Retry) {
                tracing::warn!(?error, "failed to requeue interrupted recovery pass");
            }
        }
    }
}

/// Draft faults stay local to draft operations, leaving the user root usable.
enum WorkspaceDraftStore {
    Ready(crate::DraftStore),
    Refused(String),
}

/// One open workspace. Holds the writer lock for as long as it lives,
/// so two processes can't both write the same workspace's index/graph.
/// Cheap reads are unlocked; writes go through the locked handle.
pub struct Workspace {
    entry: KnownWorkspace,
    /// Capability-rooted filesystem core: the cap-std root handle, the
    /// canonical root and its unix identity, and the transfer ceiling.
    /// Every user-path filesystem primitive routes through it.
    fs: RootedFs,
    /// Lifecycle store for drafts under this workspace's metadata key.
    /// Neither its content nor its trash belongs to the workspace root.
    draft_store: WorkspaceDraftStore,
    /// Opened lazily once the first draft has materialized `Drafts/`.
    draft_files: std::sync::OnceLock<crate::DraftFiles>,
    /// Per-draft permits ordered with discard and promotion.
    draft_operations: crate::draft_files::DraftOperations,
    paths: WorkspacePaths,
    /// Keeps live Workspace count bounded under descriptor pressure.
    /// This leaves room for editor reads, writes, PTYs, and watchers
    /// even when tests or callers try to open many workspaces at once.
    _fd_permit: crate::fd_budget::WorkspacePermit,
    #[cfg(test)]
    _index_teardown_gate: IndexTeardownGate,
    /// Opened from sidecar metadata during startup readiness probing.
    /// `OnceLock` so a sidecar that failed to open during that probe is
    /// retried on first use.
    index: std::sync::OnceLock<Index>,
    index_options: crate::index::IndexOpenOptions,
    graph: std::sync::OnceLock<GraphView>,
    /// The store of the editor's recovery records in the sidecar directory,
    /// opened on first use.
    editor_sessions: std::sync::OnceLock<crate::SidecarStore>,
    /// Cumulative rename log accumulated since the last `reindex`.
    /// Maps any path the workspace has ever known a file by to its
    /// current on-disk location, transitively closed: after `a -> b`
    /// is appended and then `b -> c`, the log holds both `a -> c`
    /// and `b -> c` so a lookup against either intermediate name
    /// resolves to the same current path.
    ///
    /// Used by `rename_with_link_rewrite` to translate graph src
    /// columns (frozen at last reindex) to the source's current
    /// location, so a file moved in a prior rename still gets its
    /// outgoing links rewritten in subsequent renames. Cleared by a
    /// `reindex` across a stable pass, one no change of the log crossed
    /// (see `rename_log_revision`), which rebuilds the graph against the
    /// live tree, making every translation recorded before it a no-op.
    rename_log: std::sync::Mutex<std::collections::HashMap<String, String>>,
    /// The rename log's revision: even at rest, odd while a publication
    /// into the log is reserved, and moved by two by every change of the
    /// log but a record (`record_renames`), so its parity stays. It is read
    /// with the map under the log's mutex, where every change of the map
    /// is made. A reopened workspace starts it at 0 whatever log it loads.
    rename_log_revision: Arc<std::sync::atomic::AtomicU64>,
    /// Pending per-file write journal. See `PENDING_WRITES_FILE`.
    /// Mutated under `write_serial` so the on-disk JSON always
    /// agrees with the in-memory map: every add-or-remove + persist
    /// pair runs while no other index_file/forget_file can interleave.
    pending_writes: std::sync::Mutex<std::collections::HashMap<String, PendingOp>>,
    /// Single derived-state mutation boundary. Per-file index/forget,
    /// replay, reconcile as a unit, full rebuild, and warm report
    /// watcher updates all take this lock. Report scope refreshes take it
    /// too, including those reached from queries; file I/O alone does not.
    /// The recovery coordinator is a separate short-lived mutex.
    write_serial: Arc<std::sync::Mutex<()>>,
    /// Serializes dashboard snapshots and read-modify-write publication.
    /// This stays separate from `write_serial`: dashboard changes are small
    /// config operations and must not wait behind an index or report walk.
    dashboard_serial: std::sync::Mutex<()>,
    /// Short-lived recovery coordinator state. This mutex is never held
    /// across replay, reconcile, or rebuild work; the derived-state
    /// mutation boundary remains a separate lock.
    recovery: std::sync::Mutex<RecoveryStatus>,
    /// Persisted-report refresh obligation, owed at open when a report file
    /// is present and again by a watcher loss on a warm report (the report
    /// fan-out shares it). Claimants inspect and update it outside the
    /// recovery-coordinator critical section.
    persisted_report_refresh: Arc<std::sync::Mutex<PersistedReportRefresh>>,
    /// One owned startup worker. It executes the metadata-derived recovery
    /// plan off the open caller and joins on ordinary workspace teardown.
    recovery_worker: RecoveryWorker,
    #[cfg(test)]
    recovery_observation: std::sync::Mutex<RecoveryObservation>,
    /// Installed by whatever process claims this workspace's recovery passes,
    /// and woken every time one is parked. The startup worker covers only the
    /// plan derived at open, so without a driver a pass requested later has no
    /// claimant at all.
    recovery_driver: std::sync::RwLock<Option<Arc<dyn RecoveryDriver>>>,
    /// Shared by the report builder, readers and the watcher.
    report: Arc<ReportSlot>,
    /// Global directory-name baseline captured from the parent `Library`.
    /// The generated scope unions this with the per-workspace additions;
    /// raw editor listings deliberately bypass both so blocked paths remain
    /// available for explicit open-on-demand operations.
    walk_filter: Arc<fs_ops::WalkFilter>,
    /// Immutable generated scope sampled by every derived-state consumer.
    /// Replacements swap one Arc under a short lock; in-flight work keeps its
    /// generation while newer recovery remains pending.
    scope_policy: Arc<std::sync::RwLock<Arc<fs_ops::IndexScopePolicy>>>,
    /// Admission to this root's sidecars, in this process and across
    /// processes. Declared last because fields drop in declaration order: it
    /// is released only after the index writer, the graph and the recovery
    /// worker are gone, so no opener is admitted beside them.
    _lock: WorkspaceLock,
}

fn run_open_recovery(workspace: std::sync::Weak<Workspace>, plan: RecoveryPlan, stop: &AtomicBool) {
    let Some(workspace) = workspace.upgrade() else {
        return;
    };
    #[cfg(test)]
    let _exit = RecoveryWorkerExit(&workspace);
    #[cfg(test)]
    workspace.observe_recovery("worker preclaim".to_string());
    #[cfg(any(test, feature = "test-hooks"))]
    open_recovery_pause_for_test(&workspace, stop);
    #[cfg(any(test, feature = "test-hooks"))]
    crate::paths::root_stall::stall_point(workspace.root());
    tracing::debug!(
        generation = plan.generation.get(),
        action = ?plan.action,
        replay_pending_writes = plan.replay_pending_writes,
        refresh_report = workspace.persisted_report_refresh_is_owed(),
        "workspace startup recovery worker started",
    );

    if plan.replay_pending_writes
        && plan.action != Some(RecoveryAction::Replay)
        && !stop.load(Ordering::Acquire)
    {
        if let Err(error) = workspace.replay_pending_writes() {
            #[cfg(test)]
            workspace.observe_recovery_result(format!("preclaim replay error: {error:?}"), true);
            tracing::warn!(
                workspace = %workspace.root().display(),
                ?error,
                "startup pending-write replay failed; the plan's pass stays pending for the recovery driver",
            );
            return;
        }
    }

    while !stop.load(Ordering::Acquire) {
        #[cfg(test)]
        workspace.observe_recovery("before claim".to_string());
        let Some(pass) = workspace.begin_recovery() else {
            break;
        };
        #[cfg(test)]
        workspace.observe_recovery(format!("claimed {pass:?}"));
        let mut result = match pass.action {
            RecoveryAction::Replay => workspace.replay_pending_writes().map(|_| ()),
            RecoveryAction::Reconcile => workspace.reconcile().map(|_| ()),
            RecoveryAction::FullRebuild => workspace.reindex(Some(stop)).map(|_| ()),
        };
        #[cfg(test)]
        workspace.observe_recovery_result(format!("action {pass:?}: {result:?}"), result.is_err());
        if result.is_ok() && !stop.load(Ordering::Acquire) {
            result = workspace.refresh_persisted_report_if_owed();
            #[cfg(test)]
            workspace.observe_recovery_result(
                format!("report refresh {pass:?}: {result:?}"),
                result.is_err(),
            );
        }
        let outcome = if result.is_ok() {
            RecoveryOutcome::Complete
        } else {
            RecoveryOutcome::Retry
        };
        let finished = workspace.finish_recovery(pass, outcome);
        #[cfg(test)]
        workspace.observe_recovery_result(
            format!("finish {pass:?} {outcome:?}: {finished:?}"),
            finished.is_err(),
        );
        if let Err(error) = finished {
            tracing::warn!(
                workspace = %workspace.root().display(),
                ?error,
                "startup recovery coordinator completion failed",
            );
            return;
        }
        if let Err(error) = result {
            // The pass was requeued by the `finish_recovery` above, which
            // announced it to the driver. Bailing here hands the retry over
            // rather than stranding it: this worker is the wrong place to
            // retry, since it exists only for the plan derived at open.
            tracing::warn!(
                workspace = %workspace.root().display(),
                generation = pass.generation.get(),
                action = ?pass.action,
                ?error,
                "startup recovery pass failed; handed the requeued pass to the recovery driver",
            );
            return;
        }
    }
}

/// Refresh repository-ignore policy before the report and user callbacks see
/// the `.gitignore` event that invalidated the current generation.
struct ScopePolicyFanOut {
    workspace: std::sync::Weak<Workspace>,
    downstream: Arc<dyn WatchCallback>,
}

impl WatchCallback for ScopePolicyFanOut {
    fn on_event(&self, event: WatchEvent) {
        if event.kind != WatchKind::ProviderError
            && [event.path.as_deref(), event.to.as_deref()]
                .into_iter()
                .flatten()
                .any(is_repository_policy_path)
        {
            if let Some(workspace) = self.workspace.upgrade() {
                if let Err(error) = workspace.refresh_repository_scope() {
                    tracing::warn!(?error, "failed to refresh repository ignore policy");
                }
            }
        }
        self.downstream.on_event(event);
    }
}

fn is_repository_policy_path(rel: &str) -> bool {
    Path::new(rel)
        .file_name()
        .is_some_and(|name| name == ".gitignore")
}

impl std::fmt::Debug for Workspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workspace")
            .field("root", &self.entry.root_path)
            .field("metadata_key", &self.entry.metadata_key)
            .finish()
    }
}

impl Workspace {
    pub(crate) fn open(
        entry: KnownWorkspace,
        walk_filter: Arc<fs_ops::WalkFilter>,
        transfer_max_bytes: u64,
        chan_home: &Path,
        index_options: crate::index::IndexOpenOptions,
    ) -> Result<(Arc<Self>, RecoveryPlan)> {
        let fd_permit = crate::fd_budget::acquire_workspace_permit()?;
        let fs = RootedFs::open(entry.root_path.clone(), transfer_max_bytes)?;
        if entry.metadata_key.is_empty() {
            return Err(ChanError::Io(format!(
                "registry entry for {:?} has empty metadata key; open the workspace via Library::open_workspace",
                entry.root_path,
            )));
        }
        let paths = ensure_workspace_metadata_dirs_in(chan_home, &entry.metadata_key)
            .map_err(|e| ChanError::io_with_context(e, "ensure workspace metadata dirs"))?;
        let lock = WorkspaceLock::acquire(&paths.lock, &fs.canonical_root())?;
        // Finish or undo the deletes a previous process did not live
        // through, before the hoist and the sweep below read the trash and
        // before any watcher or index sees the tree. It logs what it cannot
        // do and never fails the open.
        let _ = trash::replay_intents(&paths.trash, &trash::staging_root(&paths.root), &fs);
        // Rescue draft discards an older release nested under a
        // `drafts/` bucket before the sweep below reads that bucket as
        // one meta-less junk entry and reclaims it wholesale. Must run
        // before the first sweep of this open.
        let _ = trash::hoist_nested_entries(&paths.trash, "drafts");
        // Lazy GC: reclaim expired trash entries on every open. The
        // sweep is cheap enough not to need its own thread.
        // Errors are swallowed: a corrupt trash dir must never block
        // a legitimate workspace open.
        let _ = trash::sweep_expired(&paths.trash, TRASH_RETENTION_SECS);
        let draft_store = match crate::DraftStore::open_workspace(&paths.root) {
            Ok(store) => WorkspaceDraftStore::Ready(store),
            Err(error) => {
                tracing::warn!(
                    root = %paths.root.display(),
                    %error,
                    "workspace draft store unavailable"
                );
                WorkspaceDraftStore::Refused(error.to_string())
            }
        };
        // A stale `rebuild.inprogress` marker means the previous
        // reindex did not finish atomically. Promote it to a
        // pending full-rebuild plan. The plan runs on the owned recovery
        // worker after open returns.
        let needs_rebuild = paths.graph_dir.join(REBUILD_MARKER).exists();
        if needs_rebuild {
            tracing::warn!(
                workspace = %entry.root_path.display(),
                "rebuild.inprogress marker found at open; full reindex required",
            );
        }
        // Rehydrate the rename log from disk. A previous process
        // session's renames must remain visible to the link-rewrite
        // path; without this, a chain spanning a crash silently
        // breaks. Best-effort: a missing or malformed file falls
        // back to an empty map (the next reindex would rebuild the
        // graph either way).
        let rename_log = load_rename_log(&paths.graph_dir);
        // Rehydrate the pending-writes journal: any entries still
        // present mean a previous index_file / forget_file crashed
        // between the graph and index commits. The startup plan replays
        // these entries off the open caller. Best-effort against malformed
        // JSON, same rationale as the rename log.
        let pending_writes = load_pending_writes(&paths.graph_dir);
        let needs_replay_writes = !pending_writes.is_empty();
        if needs_replay_writes {
            tracing::warn!(
                workspace = %entry.root_path.display(),
                count = pending_writes.len(),
                "pending_writes journal non-empty at open; replay required",
            );
        }
        // Probe persisted graph and search metadata only. No workspace path is
        // visited. A populated pair needs an offline-change reconcile, an empty
        // pair stays on the existing cold-boot path, and unreadable or
        // graph-populated/search-empty state requests a rebuild.
        let (graph, graph_populated) = match GraphView::open(&paths.graph_db) {
            Ok(graph) => match graph.files() {
                Ok(files) => (Some(graph), Some(!files.is_empty())),
                Err(error) => {
                    tracing::warn!(
                        workspace = %entry.root_path.display(),
                        ?error,
                        "graph readiness probe failed; full rebuild required",
                    );
                    (Some(graph), None)
                }
            },
            Err(error) => {
                tracing::warn!(
                    workspace = %entry.root_path.display(),
                    ?error,
                    "graph open failed during readiness probe; full rebuild required",
                );
                (None, None)
            }
        };
        let index_config = crate::index::config::load(&paths.index)
            .map_err(|error| ChanError::Search(error.to_string()))?;
        let (index, index_populated) =
            match Index::open_with_options(&entry.root_path, &paths.index, index_options.clone()) {
                Ok(index) => {
                    let populated = index.stats().indexed_docs > 0;
                    (Some(index), Some(populated))
                }
                Err(error) => {
                    tracing::warn!(
                        workspace = %entry.root_path.display(),
                        ?error,
                        "search readiness probe failed; full rebuild required",
                    );
                    (None, None)
                }
            };
        let state_readiness = match (graph_populated, index_populated) {
            (Some(false), Some(false)) => PersistedStateReadiness::Cold,
            (Some(true), Some(false)) | (None, _) | (_, None) => {
                PersistedStateReadiness::Inconsistent
            }
            (Some(_), Some(true)) => PersistedStateReadiness::Populated,
        };
        let refresh_report = paths.report.is_file();
        let (recovery, recovery_plan) = RecoveryPlan::derive(
            needs_rebuild,
            needs_replay_writes,
            state_readiness,
            refresh_report,
        );
        let mut configured = walk_filter.excluded_dir_names.clone();
        configured.extend(index_config.excluded_dirs);
        let scope_policy = Arc::new(fs_ops::IndexScopePolicy::new(
            entry.root_path.clone(),
            recovery.generation,
            fs_ops::WalkFilter::new(configured),
        )?);
        if let Some(index) = &index {
            index.set_scope_policy(Arc::clone(&scope_policy));
        }
        let index_cell = {
            let cell = std::sync::OnceLock::new();
            if let Some(index) = index {
                let _ = cell.set(index);
            }
            cell
        };
        let graph_cell = {
            let cell = std::sync::OnceLock::new();
            if let Some(graph) = graph {
                let _ = cell.set(graph);
            }
            cell
        };
        #[cfg(test)]
        let index_teardown_gate = IndexTeardownGate(fs.root().to_path_buf());
        let workspace = Arc::new(Self {
            entry,
            fs,
            draft_store,
            draft_files: std::sync::OnceLock::new(),
            draft_operations: crate::draft_files::DraftOperations::default(),
            paths,
            _fd_permit: fd_permit,
            #[cfg(test)]
            _index_teardown_gate: index_teardown_gate,
            index: index_cell,
            index_options,
            graph: graph_cell,
            editor_sessions: std::sync::OnceLock::new(),
            rename_log: std::sync::Mutex::new(rename_log),
            rename_log_revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            pending_writes: std::sync::Mutex::new(pending_writes),
            write_serial: Arc::new(std::sync::Mutex::new(())),
            dashboard_serial: std::sync::Mutex::new(()),
            recovery: std::sync::Mutex::new(recovery),
            persisted_report_refresh: Arc::new(std::sync::Mutex::new(if refresh_report {
                PersistedReportRefresh::Owed
            } else {
                PersistedReportRefresh::Settled
            })),
            recovery_worker: RecoveryWorker::new(),
            #[cfg(test)]
            recovery_observation: std::sync::Mutex::new(RecoveryObservation::new(format!(
                "plan needs_rebuild={needs_rebuild} replay_pending_writes={needs_replay_writes} readiness={state_readiness:?} refresh_report={refresh_report} action={:?}",
                recovery_plan.action
            ))),
            recovery_driver: std::sync::RwLock::new(None),
            report: Arc::new(ReportSlot::default()),
            walk_filter,
            scope_policy: Arc::new(std::sync::RwLock::new(scope_policy)),
            _lock: lock,
        });

        Ok((workspace, recovery_plan))
    }

    pub(crate) fn start_open_recovery(self: &Arc<Self>, plan: RecoveryPlan) -> Result<()> {
        self.recovery_worker.start(Arc::downgrade(self), plan)
    }

    #[cfg(test)]
    fn observe_recovery(&self, event: String) {
        self.recovery_observation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record(event);
    }

    #[cfg(test)]
    fn observe_recovery_result(&self, result: String, failed: bool) {
        let mut observation = self
            .recovery_observation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if failed {
            observation.last_error = Some(result.clone());
        }
        observation.last_result = Some(result.clone());
        observation.record(result);
    }

    #[cfg(test)]
    pub(crate) fn recovery_observation_for_test(&self) -> RecoveryObservation {
        self.recovery_observation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn recovery_worker_running_for_test(&self) -> bool {
        self.recovery_worker.is_running()
    }

    /// Cancel and synchronously join the owned startup recovery worker.
    ///
    /// Hosts call this before dropping their last workspace handle so a
    /// crash-recovery full rebuild cannot retain the workspace flock across
    /// close and block an immediate reopen.
    pub fn stop_open_recovery(&self) {
        self.recovery_worker.stop_and_join();
    }

    /// Rescan the report when a refresh is owed: by the open-time recovery
    /// plan over a persisted report, or by a watcher loss on a warm one.
    ///
    /// Recovery claimants call this after their pass action succeeds and before
    /// they finish the pass. A settled obligation is a no-op, a failed or
    /// unwound refresh remains owed, and a concurrent caller receives an error.
    /// That error is the same `ChanError::Io` a failed rescan returns, so a
    /// caller cannot tell the two apart. Callers that refresh only between
    /// claiming a pass through [`Workspace::begin_recovery`] and finishing it
    /// never meet that error from one another, because `begin_recovery` hands
    /// out one active pass at a time.
    pub fn refresh_persisted_report_if_owed(&self) -> Result<()> {
        {
            let mut refresh = self.persisted_report_refresh.lock().unwrap();
            match *refresh {
                PersistedReportRefresh::Settled => return Ok(()),
                PersistedReportRefresh::Owed => *refresh = PersistedReportRefresh::Refreshing,
                PersistedReportRefresh::Refreshing
                | PersistedReportRefresh::RefreshingOwedAgain => {
                    return Err(ChanError::Io(
                        "persisted report refresh is already running".to_string(),
                    ));
                }
            }
        }
        let mut refresh_guard = PersistedReportRefreshGuard {
            state: &self.persisted_report_refresh,
            settled: false,
        };

        #[cfg(test)]
        let result = report_refresh_probe(self).and_then(|()| self.rescan_persisted_report());
        #[cfg(not(test))]
        let result = self.rescan_persisted_report();
        refresh_guard.settled = result.is_ok();
        result
    }

    fn persisted_report_refresh_is_owed(&self) -> bool {
        *self.persisted_report_refresh.lock().unwrap() != PersistedReportRefresh::Settled
    }

    #[cfg(test)]
    pub(crate) fn join_open_recovery(&self) {
        self.recovery_worker.join();
    }

    /// Latest recovery or policy generation known to this workspace.
    pub fn generation(&self) -> WorkspaceGeneration {
        self.recovery.lock().unwrap().generation
    }

    /// Snapshot the recovery coordinator without waiting for recovery work.
    pub fn recovery_status(&self) -> RecoveryStatus {
        *self.recovery.lock().unwrap()
    }

    /// Consumer-facing readiness without exposing the coordinator lock.
    pub fn readiness(&self) -> WorkspaceReadiness {
        self.recovery_status().into()
    }

    /// Install the process that claims this workspace's recovery passes.
    ///
    /// Replaces any previous driver. A pass that is already pending is
    /// announced to the new driver immediately, so one parked before the
    /// driver existed -- by a policy refresh during boot, or by the startup
    /// worker bailing on a failed pass -- is picked up instead of waiting for
    /// whatever request happens to come along next.
    pub fn set_recovery_driver(&self, driver: Arc<dyn RecoveryDriver>) {
        *self.recovery_driver.write().unwrap() = Some(driver);
        if let Some(pending) = self.recovery_status().pending {
            self.wake_recovery_driver(pending.generation);
        }
    }

    /// Uninstall `driver` if it is still the installed one.
    ///
    /// For a claimant that stops: once it is gone, a pass requeued or parked
    /// reads as unowned instead of waking an executor nobody runs. Only the
    /// driver handed in is removed, so a claimant that stops after a successor
    /// was installed leaves the successor in place.
    pub fn clear_recovery_driver(&self, driver: &Arc<dyn RecoveryDriver>) {
        let mut installed = self.recovery_driver.write().unwrap();
        if installed
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, driver))
        {
            *installed = None;
        }
    }

    /// True when a pending pass has no claimant: nothing is executing it, the
    /// startup worker has exited, and no driver is installed or the installed
    /// one reports itself closed. Such a pass never converges, so consumers
    /// must report it rather than render it as recovery in progress.
    pub fn recovery_is_unowned(&self) -> bool {
        let status = self.recovery_status();
        status.active.is_none()
            && status.pending.is_some()
            && !self.recovery_worker.is_running()
            && !self.has_open_recovery_driver()
    }

    /// Whether an installed driver can still claim a pass. The driver is
    /// foreign code, so it is asked after its lock is released.
    fn has_open_recovery_driver(&self) -> bool {
        let driver = self.recovery_driver.read().unwrap().clone();
        driver.is_some_and(|driver| !driver.is_closed())
    }

    /// Announce a pending generation to the installed driver.
    ///
    /// Never called with the recovery lock held: the driver is foreign code and
    /// may read the coordinator back.
    fn wake_recovery_driver(&self, generation: WorkspaceGeneration) {
        let driver = self.recovery_driver.read().unwrap().clone();
        if let Some(driver) = driver {
            driver.wake(generation);
        }
    }

    /// Request convergence for a lossy signal such as provider overflow.
    ///
    /// Equivalent requests coalesce into the existing pending generation.
    pub fn request_recovery(&self, action: RecoveryAction) -> WorkspaceGeneration {
        let generation = {
            let mut status = self.recovery.lock().unwrap();
            match status.pending {
                Some(mut pending) => {
                    pending.action = std::cmp::max(pending.action, action);
                    status.pending = Some(pending);
                    pending.generation
                }
                None => {
                    let generation = status.generation.next();
                    status.generation = generation;
                    status.pending = Some(RecoveryPass { generation, action });
                    generation
                }
            }
        };
        self.wake_recovery_driver(generation);
        generation
    }

    /// Request convergence for an immutable policy replacement.
    ///
    /// Every policy replacement advances the generation. Pending work can
    /// collapse into the newest generation while retaining action dominance.
    pub fn request_policy_recovery(&self, action: RecoveryAction) -> WorkspaceGeneration {
        let generation = {
            let mut status = self.recovery.lock().unwrap();
            let generation = status.generation.next();
            status.generation = generation;
            let action = status
                .pending
                .map(|pending| std::cmp::max(pending.action, action))
                .unwrap_or(action);
            status.pending = Some(RecoveryPass { generation, action });
            generation
        };
        self.wake_recovery_driver(generation);
        generation
    }

    /// Move pending recovery into the single active slot.
    pub fn begin_recovery(&self) -> Option<RecoveryPass> {
        let mut status = self.recovery.lock().unwrap();
        if status.active.is_some() {
            return None;
        }
        let pass = status.pending.take()?;
        status.active = Some(pass);
        Some(pass)
    }

    /// Complete or requeue one active recovery pass.
    pub fn finish_recovery(
        &self,
        pass: RecoveryPass,
        outcome: RecoveryOutcome,
    ) -> Result<RecoveryStatus> {
        let outcome =
            if outcome == RecoveryOutcome::Complete && self.persisted_report_refresh_is_owed() {
                RecoveryOutcome::Retry
            } else {
                outcome
            };
        let status = {
            let mut status = self.recovery.lock().unwrap();
            if status.active != Some(pass) {
                return Err(ChanError::Io(format!(
                    "recovery pass is not active: generation {}",
                    pass.generation.get()
                )));
            }
            status.active = None;
            match outcome {
                RecoveryOutcome::Complete
                | RecoveryOutcome::CompleteWithReportRefreshOwed
                | RecoveryOutcome::Failed => {
                    status.completed_generation =
                        std::cmp::max(status.completed_generation, pass.generation);
                }
                RecoveryOutcome::Retry => {
                    status.pending = Some(match status.pending {
                        Some(pending) => RecoveryPass {
                            generation: pending.generation,
                            action: std::cmp::max(pending.action, pass.action),
                        },
                        None => pass,
                    });
                }
            }
            *status
        };
        // A requeued pass is pending again with nothing holding it. The caller
        // that just gave it up may be about to exit -- the startup worker does
        // exactly that on a failed pass -- so the driver has to hear about the
        // retry or it never runs.
        if outcome == RecoveryOutcome::Retry {
            if let Some(pending) = status.pending {
                self.wake_recovery_driver(pending.generation);
            }
        }
        Ok(status)
    }

    fn recovery_execution(&self, action: RecoveryAction) -> RecoveryExecutionGuard<'_> {
        let mut status = self.recovery.lock().unwrap();
        let pass = if status.active.is_some()
            || status
                .pending
                .is_some_and(|pending| pending.action > action)
        {
            None
        } else {
            let pass = match status.pending.take() {
                Some(mut pending) => {
                    pending.action = std::cmp::max(pending.action, action);
                    pending
                }
                None => {
                    let generation = status.generation.next();
                    status.generation = generation;
                    RecoveryPass { generation, action }
                }
            };
            status.active = Some(pass);
            Some(pass)
        };
        drop(status);
        RecoveryExecutionGuard {
            workspace: self,
            pass,
        }
    }

    /// True when the last reindex did not run to completion (either
    /// because the process crashed between graph rebuild and BM25
    /// commit, or because a marker from a prior install still
    /// lingers). Startup recovery consumes this automatically; callers
    /// can use the projection to avoid serving a not-yet-ready index.
    pub fn needs_rebuild(&self) -> bool {
        let status = self.recovery_status();
        status
            .active
            .into_iter()
            .chain(status.pending)
            .any(|pass| pass.action == RecoveryAction::FullRebuild)
    }

    /// True while a full-rebuild recovery pass is active. The
    /// Web App / WebSocket fan-out uses this on first connect to
    /// render "indexing..." without having to wait for the next
    /// `ProgressEvent` push; combine with `index_stats()` for the
    /// chunk count and `needs_rebuild()` for the "needs catch-up"
    /// signal. Direct reindex calls own a recovery guard; externally
    /// coordinated calls use the pass begun by their caller.
    pub fn is_reindexing(&self) -> bool {
        self.recovery_status()
            .active
            .is_some_and(|pass| pass.action == RecoveryAction::FullRebuild)
    }

    /// Validate `rel` for use with the cap-std `Dir`. Returns a
    /// pure-Component::Normal PathBuf or a `PathEmpty` / `PathEscape`
    /// error. cap-std would refuse a bad path anyway; this gate
    /// gives crisp error variants.
    fn rel(&self, rel: &str) -> Result<std::path::PathBuf> {
        self.fs.rel(rel)
    }

    /// Resolve a public workspace path to a host path under the user root.
    /// Sidecar drafts use their own capability root.
    pub fn resolve_physical_path(&self, rel: &str) -> Result<std::path::PathBuf> {
        self.fs.resolve_physical_path(rel)
    }

    /// Resolve a promotion target through the workspace file facade.
    /// A missing tail is allowed; the draft store applies no-clobber
    /// publication after this guarded resolution.
    pub fn resolve_write_target(&self, rel: &str) -> Result<(String, std::path::PathBuf)> {
        self.ensure_root_available()?;
        let rel = fs_ops::validate_rel(rel)?;
        let rel = fs_ops::rel_path_text(&rel);
        let abs = self.fs.resolve_physical_path(&rel)?;
        Ok((rel, abs))
    }

    /// Resolve a public chan path to an existing real directory.
    pub fn resolve_physical_dir(&self, rel: &str) -> Result<std::path::PathBuf> {
        self.fs.resolve_physical_dir(rel)
    }

    /// Convert an absolute path under the user root into a workspace path.
    /// Sidecar drafts are outside this mapping.
    pub fn physical_path_to_virtual(&self, path: &std::path::Path) -> Option<String> {
        self.fs.physical_path_to_virtual(path)
    }

    /// The workspace root as registered (see `canonical_root` for the
    /// resolved form).
    pub fn root(&self) -> &std::path::Path {
        self.fs.root()
    }

    /// Transfer ceiling captured from the Library that opened this workspace;
    /// it bounds opaque-byte writes and downloads.
    pub fn transfer_max_bytes(&self) -> u64 {
        self.fs.transfer_max_bytes()
    }

    /// Verify that the workspace root still resolves to the directory this
    /// handle was opened for.
    ///
    /// The capability directory remains usable as an object after its path is
    /// recursively removed on Unix. Callers that are about to publish a tenant
    /// or begin a new root-dependent operation therefore cannot infer path
    /// availability from the open handle alone. This check deliberately uses
    /// the live path and the same file-shape contract as `Workspace::open`:
    /// missing roots are typed, and a root replaced by a symlink or non-
    /// directory is refused.
    pub fn ensure_root_available(&self) -> Result<()> {
        self.fs.ensure_root_available()
    }

    /// Re-check the root's mount and adopt a remount in place, reporting
    /// whether the capability handle was replaced.
    ///
    /// A network filesystem that is remounted underneath a live workspace
    /// leaves this process holding a handle bound to the dead connection:
    /// every operation on it answers `ENOTCONN` forever even though the path
    /// is healthy again, and re-opening the workspace is refused because we
    /// still hold its writer lock. The host's health probe calls this so the
    /// workspace recovers without a restart. A remount is adopted only when
    /// the root still resolves to the same path with the same inode on a new
    /// device; a different directory at the path stays
    /// [`ChanError::WorkspaceRootMissing`].
    pub fn revalidate_root(&self) -> Result<bool> {
        #[cfg(any(test, feature = "test-hooks"))]
        let _step = crate::paths::root_stall::REVALIDATE_ROOT.open();
        self.fs.revalidate()
    }

    /// Like [`exists`](Self::exists), with `Ok(false)` reserved for a missing
    /// name or an entry that is not a regular file. Other lookup failures
    /// are errors, including [`ChanError::RootUnavailable`] for recognized
    /// Unix transport errors. Use this when absence would discard state.
    pub fn try_exists(&self, rel: &str) -> Result<bool> {
        self.fs.try_exists(rel)
    }

    /// Canonical workspace root captured when the writer handle opened.
    pub fn canonical_root(&self) -> std::path::PathBuf {
        self.fs.canonical_root()
    }

    /// Stable registry key for this workspace's sidecar state.
    pub fn metadata_key(&self) -> &str {
        &self.entry.metadata_key
    }

    /// Effective display label: configured name, then root basename.
    pub fn display_name(&self) -> String {
        self.entry.display_name.clone().unwrap_or_else(|| {
            self.fs
                .canonical_root()
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.fs.canonical_root().display().to_string())
        })
    }

    /// Per-workspace paths (sessions, index dir, graph DB, lock).
    /// Exposed for apps that want to put their own state alongside
    /// chan-workspace's.
    pub fn paths(&self) -> &WorkspacePaths {
        &self.paths
    }

    /// The store of the editor's recovery records, under this workspace's
    /// sidecar directory in the chan home
    /// ([`WorkspacePaths::editor_sessions`]) and outside the workspace's own
    /// tree. Opened, and its directory created, on first use, with every
    /// directory above the store's own up to and with the chan home synced,
    /// so the store's root survives a crash. A write of one of its files
    /// whole is bounded by [`RECOVERY_RECORD_LIMIT`], never by the transfer
    /// ceiling; each writer bounds its own record within that.
    pub fn editor_sessions(&self) -> Result<&crate::SidecarStore> {
        if let Some(store) = self.editor_sessions.get() {
            return Ok(store);
        }
        // The sidecar directory is `<chan home>/workspaces/<key>`; a relative
        // configuration may leave no chan home to name but the current one.
        let home = self
            .paths
            .root
            .parent()
            .and_then(Path::parent)
            .filter(|home| !home.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let store = crate::SidecarStore::open(
            self.paths.editor_sessions.clone(),
            home,
            RECOVERY_RECORD_LIMIT,
        )?;
        Ok(self.editor_sessions.get_or_init(|| store))
    }

    /// The directory-name blocklist this Workspace applies to its
    /// reindex walks. Snapshot from the parent Library at open
    /// time; survives across reindex calls. Editor-visible walks
    /// (the file tree, search, trash) do not consult it.
    pub fn walk_filter(&self) -> &fs_ops::WalkFilter {
        &self.walk_filter
    }

    /// Immutable generated scope currently shared by derived-state consumers.
    pub fn scope_policy(&self) -> Arc<fs_ops::IndexScopePolicy> {
        Arc::clone(&self.scope_policy.read().unwrap())
    }

    /// Structural bootstrap snapshot of the workspace root: the immediate
    /// files + directories, each directory carrying its recursive
    /// (filtered) subtree file count and byte total, plus the
    /// whole-workspace aggregate. Stat-only (no content read), filtered by
    /// the same `WalkFilter` the indexer uses. This is the spine the
    /// UI renders before the paced index / report jobs run; deeper
    /// levels load lazily on File Browser expand / Graph depth.
    pub fn bootstrap(&self) -> Result<crate::bootstrap::BootstrapTree> {
        let policy = self.scope_policy();
        crate::bootstrap::bootstrap_root_scoped(self.root(), &policy)
    }

    /// Bootstrap snapshot for a nested directory at workspace-relative
    /// `rel` ("" is the root, equivalent to `bootstrap()`). Same
    /// eager-level shape as `bootstrap`; used when a caller wants the
    /// subtree-stats shape for an expanded directory rather than the
    /// plain per-file listing.
    pub fn bootstrap_dir(&self, rel: &str) -> Result<crate::bootstrap::BootstrapTree> {
        let policy = self.scope_policy();
        crate::bootstrap::bootstrap_dir_scoped(self.root(), rel, &policy)
    }

    // ---- filesystem primitives (path-based, rel-only) ----
    //
    // Every entry point here routes through the cap-std `Dir`
    // opened at `Workspace::open`. cap-std uses openat-per-component
    // with O_NOFOLLOW (or RESOLVE_BENEATH on Linux openat2), so a
    // mid-path symlink swap between path validation and the actual
    // op cannot escape the workspace root. Reads additionally call
    // `ensure_regular_file_in` (lstat) so we never block on a FIFO,
    // drain a device, or follow a symlink off the workspace. Writes
    // that target an existing path use the same classification and
    // temp-file probe through `ensure_writable`.

    /// Classify a workspace-relative path through the capability sandbox.
    ///
    /// A missing leaf is a normal value. Lexical traversal and mid-path
    /// symlink escapes remain typed errors.
    pub fn classify_workspace_path(&self, rel: &str) -> Result<WorkspacePath> {
        self.fs.classify_workspace_path(rel)
    }

    /// Verify that an atomic replacement can create its same-directory temp.
    ///
    /// Existing targets must be writable regular files. Missing targets are
    /// allowed, and their parent directories are created with the same
    /// semantics as the eventual write.
    pub fn ensure_writable(&self, rel: &str) -> Result<WritableFile> {
        self.fs.ensure_writable(rel)
    }

    /// Whether the target and its existing parent look writable, without
    /// creating a directory or temporary. A future exclusive create can
    /// still fail, for example under an ACL. Use [`Self::ensure_writable`]
    /// to preflight a write.
    pub fn writable_hint(&self, rel: &str) -> bool {
        self.fs.writable_hint(rel).is_ok()
    }

    /// The file a write at `rel` would replace, judged as
    /// [`ensure_writable`](Self::ensure_writable) judges its target, by a
    /// look that makes no folder: for a caller that judges a write before it
    /// commits, so a write refused then leaves no folder behind. A folder on
    /// the way that is missing, or is a file, finds no target.
    pub fn writable_target(&self, rel: &str) -> Result<WritableFile> {
        self.fs.writable_target(rel)
    }

    /// [`write_atomic_stream`](Self::write_atomic_stream) in two steps:
    /// stream the body from `feed` into a temporary beside the file, with
    /// the same gates, budget and UTF-8 policy, and publish nothing. The
    /// caller publishes it with [`commit_staged`](Self::commit_staged), on
    /// any thread, after what must come between the body and the rename
    /// (a lock, a judgment of the write); dropping it removes the temporary.
    pub fn stage_atomic_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<StagedWrite>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.fs.stage_atomic_stream(rel, kind, feed)
    }

    /// Publish a write [`stage_atomic_stream`](Self::stage_atomic_stream)
    /// staged over its file, and report what the name holds after. A write
    /// whose folder was renamed aside, replaced or moved out of the root
    /// since it was staged publishes nothing and is
    /// [`ChanError::WriteConflict`], naming the time of the file at its path
    /// now.
    ///
    /// Once the publication call returned success, the file's folder is
    /// synced, the root is checked and the name is looked at once, through
    /// one handle opened for reading without following a link: each passed
    /// is [`Committed::Written`], with that look's stat and, where the handle
    /// is the file the write made, the handle itself
    /// ([`crate::WrittenFile`]); the first that failed is
    /// [`Committed::Unconfirmed`] with its error, the root's loss first. A
    /// failure carries its error and a [`Published`] status:
    /// [`Published::No`] for every failure that left nothing at the name
    /// (before the publication call, or a create the name refused), and
    /// [`Published::Unknown`] for a publication call that failed without
    /// telling.
    pub fn commit_staged(
        &self,
        staged: StagedWrite,
    ) -> std::result::Result<Committed, WriteFailure> {
        self.fs
            .commit_staged_reported(staged, fs_ops::Publication::Replace)
    }

    /// [`commit_staged`](Self::commit_staged) for a write judged
    /// create-only, with its answers: the file takes its name only where
    /// nothing has it, by a rename that refuses an existing destination, so
    /// a file another program put at the path after the caller's look is
    /// kept and the write is [`ChanError::WriteConflict`], naming that
    /// file's time, [`Published::No`]. A filesystem with neither the
    /// no-replace rename nor hard links copies into a new file, which the
    /// look never holds as the written file.
    pub fn commit_staged_create_only(
        &self,
        staged: StagedWrite,
    ) -> std::result::Result<Committed, WriteFailure> {
        self.fs
            .commit_staged_reported(staged, fs_ops::Publication::CreateOnly)
    }

    /// [`stage_atomic_stream`](Self::stage_atomic_stream) for a file that
    /// must not exist yet, to be published by
    /// [`commit_staged_create_new`](Self::commit_staged_create_new). Any
    /// entry at the path (a file, a read-only file, a directory, a symlink,
    /// a special file) is [`ChanError::PathAlreadyExists`] before the body
    /// streams, and the body is held to the budget of a new file.
    pub fn stage_create_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<StagedWrite>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.fs.stage_create_stream(rel, kind, feed)
    }

    /// [`commit_staged`](Self::commit_staged) for a write that creates a
    /// file: it takes its name only where nothing has it, by a rename that
    /// refuses an existing destination, and reads no mode or attribute from
    /// what is there. An entry of any kind that took the path after the
    /// staging is kept and the write is [`ChanError::PathAlreadyExists`]; a
    /// folder moved or replaced since the staging is
    /// [`ChanError::WriteConflict`], as for `commit_staged`.
    pub fn commit_staged_create_new(&self, staged: StagedWrite) -> Result<FileStat> {
        self.fs
            .commit_staged(staged, fs_ops::Publication::CreateNew)
    }

    /// [`commit_staged`](Self::commit_staged) for a replace judged by
    /// [`judge_file`](Self::judge_file) before its body streamed: the body
    /// replaces the file only while the path still names the judged file,
    /// unwritten (the same file, the same length and modification time),
    /// looked at once more after the body is synced. A file renamed in,
    /// written, removed, or replaced by a symlink or a directory since the
    /// judgment is kept, and the write is [`ChanError::WriteConflict`]
    /// naming the time of the regular file at the path now, if one is.
    pub fn commit_staged_judged(
        &self,
        staged: StagedWrite,
        judgment: crate::FileJudgment,
    ) -> Result<FileStat> {
        self.fs.commit_staged_judged(staged, judgment)
    }

    /// Whether the folder `staged` was made in is the folder its path names
    /// now, as [`commit_staged`](Self::commit_staged) judges it, by a look
    /// that makes no folder: a caller that would make the path's folders
    /// before the commit (a writability preflight) asks this first, so a
    /// write whose folder moved away leaves no folder at its path.
    pub fn staged_folder_is_named(&self, staged: &StagedWrite) -> Result<bool> {
        self.fs.staged_folder_is_named(staged)
    }

    /// Open a stage of the write [`stage_atomic_stream`](Self::stage_atomic_stream)
    /// makes, which may replace a file, in the folder `rel` names, which
    /// must already exist, and feed nothing yet.
    ///
    /// The gates, budget, UTF-8 policy and judgment of the target are
    /// `stage_atomic_stream`'s, and the budget and policy are fixed here
    /// for the feed. No folder is made anywhere: not the folders on the
    /// way, and no probe temporary in the folder, whose own temporary, made
    /// now, shows it takes one. A folder missing on the way is
    /// [`ChanError::NotFound`] naming the folder `rel` names (`not found:
    /// <folder>`), with nothing made; anything else on the way that is not
    /// a folder is what [`missing_folders`](Self::missing_folders) answers
    /// for it; a read-only folder is refused as the preflight refuses it.
    ///
    /// The answer holds the temporary, in the folder the path named when
    /// the stage opened, and that folder's handle, and no byte of a body:
    /// a caller may let its locks on the path go once it has it, and feed
    /// it on another thread ([`feed_stage`](Self::feed_stage)). Its commit
    /// publishes only while the path still names that folder.
    pub fn open_stage_in_existing(&self, rel: &str, kind: AtomicWriteKind) -> Result<OpenStage> {
        self.fs.open_stage_in_existing(rel, kind)
    }

    /// [`open_stage_in_existing`](Self::open_stage_in_existing) for the
    /// write [`stage_create_stream`](Self::stage_create_stream) makes,
    /// which must find no entry: any entry at `rel` is
    /// [`ChanError::PathAlreadyExists`] before the folder is opened, the
    /// editable-text gate is asked of a free name only, and the budget is a
    /// new file's. Its commit is
    /// [`commit_staged_create_new`](Self::commit_staged_create_new).
    pub fn open_create_stage_in_existing(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
    ) -> Result<OpenStage> {
        self.fs.open_create_stage_in_existing(rel, kind)
    }

    /// Stream the body from `feed` into the temporary of `open`, under the
    /// budget and UTF-8 policy fixed when it opened, and answer the staged
    /// write, as [`stage_atomic_stream`](Self::stage_atomic_stream) answers
    /// it: [`staged_folder_is_named`](Self::staged_folder_is_named) and
    /// every commit work on it as on any staged write. The root is checked
    /// first. A feed that fails removes the temporary and is that failure.
    pub fn feed_stage<F>(&self, open: OpenStage, feed: F) -> Result<StagedWrite>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.fs.feed_stage(open, feed)
    }

    /// Sync the temporary of `staged` ahead of its commit, readied for a
    /// commit that creates its file
    /// ([`commit_staged_create_new`](Self::commit_staged_create_new),
    /// [`commit_staged_create_only`](Self::commit_staged_create_only)):
    /// nothing is taken from what is at the name.
    ///
    /// The stage remembers that it was synced and what was set on it. Its
    /// commit captures the mode and attributes as that commit always does
    /// and compares: the same as set ahead, or none either time, and it
    /// neither sets nor syncs anything more; others captured, and it sets
    /// them and syncs the temporary again before its publication, so the
    /// file published was synced after its last change. A temporary that
    /// was given a file's mode and attributes ahead publishes nothing where
    /// its commit captures none (a create, or a replace whose name no
    /// longer holds a regular file): the temporary is removed and the
    /// answer is [`ChanError::WriteConflict`], as for a folder no longer
    /// named. A sync that fails is the error and spends the stage, since a
    /// second `fsync` after a failed one can answer success without the
    /// data having reached the disk: every later ahead sync or commit of it
    /// answers [`ChanError::Io`] saying an earlier sync of the temporary
    /// failed, syncs nothing and publishes nothing, a commit removing the
    /// temporary, and dropping it removes the temporary too. Every sync of
    /// a staged temporary, ahead or at its commit, meets `durability_hooks`
    /// first.
    pub fn sync_staged_create(&self, staged: &mut StagedWrite) -> Result<()> {
        self.fs.sync_staged(staged, fs_ops::Ahead::Create)
    }

    /// [`sync_staged_create`](Self::sync_staged_create), readied for a
    /// commit that replaces the regular file at the name
    /// ([`commit_staged`](Self::commit_staged)): its mode and extended
    /// attributes are captured as that commit captures them, through the
    /// folder the temporary was made in, nothing where no regular file has
    /// the name, and set on the temporary before it is synced.
    pub fn sync_staged_replace(&self, staged: &mut StagedWrite) -> Result<()> {
        self.fs.sync_staged(staged, fs_ops::Ahead::Replace)
    }

    /// [`sync_staged_create`](Self::sync_staged_create), readied for a
    /// commit that replaces the file `judgment` judged
    /// ([`commit_staged_judged`](Self::commit_staged_judged)): that file's
    /// mode and extended attributes are captured as that commit captures
    /// them, through the folder the temporary was made in, and set on the
    /// temporary before it is synced.
    pub fn sync_staged_judged(
        &self,
        staged: &mut StagedWrite,
        judgment: &crate::FileJudgment,
    ) -> Result<()> {
        self.fs.sync_staged(staged, fs_ops::Ahead::Judged(judgment))
    }

    /// The body `staged` holds, as text: read from its start through the
    /// temporary's own handle, never by the path, and at most `limit` bytes.
    /// A body over `limit` is [`ChanError::WriteTooLarge`], as a text write
    /// over its budget is, and bytes that are not UTF-8 are
    /// [`ChanError::NonUtf8EditableText`], as a body bound for an editable
    /// text file is refused. The staged write is left as it was: it can
    /// still be published or dropped.
    pub fn read_staged_text(&self, staged: &StagedWrite, limit: u64) -> Result<String> {
        self.fs.read_staged_text(staged, limit)
    }

    /// Publish `text` over the file `judgment` judged
    /// ([`judge_file`](Self::judge_file)), from the temporary `staged` made,
    /// which may hold another body: the temporary then holds `text` alone.
    ///
    /// `text` is held to what
    /// [`write_text_if_unchanged_reported`](Self::write_text_if_unchanged_reported)
    /// holds its text to: an editable-text name
    /// ([`ChanError::NotEditableText`]) and the text budget of a write over
    /// the judged file's length ([`ChanError::WriteTooLarge`]). The
    /// temporary takes the judged file's mode and extended attributes, is
    /// synced, and replaces the file only in the folder it was made in, only
    /// while the root and that folder are the ones the path names, and only
    /// while the path names the judged file, unwritten (the same file,
    /// length and modification time), looked at just before the rename. The
    /// file's folder and then every directory above it up to and with the
    /// root are synced after, as the reported conditional write syncs them.
    /// Success answers the file's stat, taken after the write.
    ///
    /// A failure carries its error and a [`Published`] status:
    ///
    /// - [`Published::No`]: nothing of `text` can be at the name. The checks
    ///   above, the temporary's write and sync, a folder or root no longer
    ///   named, and a path that no longer names the judged file
    ///   ([`ChanError::WriteConflict`], or the root's loss where the root is
    ///   lost) all fail before the rename is made.
    /// - [`Published::Unknown`]: the name may hold `text`. A rename that
    ///   failed, and every failure after it: a sync, the root's check, the
    ///   final stat.
    ///
    /// The temporary is removed on every failure. The last look and the
    /// rename are two adjacent calls, and a rewrite in place that keeps the
    /// length and puts the modification time back is not seen.
    pub fn publish_staged_text_judged(
        &self,
        staged: StagedWrite,
        judgment: crate::FileJudgment,
        text: &str,
    ) -> std::result::Result<FileStat, WriteFailure> {
        self.fs.publish_staged_text_judged(staged, judgment, text)
    }

    /// Atomically replace one workspace file from caller-fed chunks.
    ///
    /// The target is untouched unless `feed` returns success and every chunk
    /// satisfies the selected budget and UTF-8 policy. The body publishes
    /// only into the folder the path names once it is synced: a folder moved
    /// or replaced meanwhile is [`ChanError::WriteConflict`], and nothing is
    /// written in either folder.
    pub fn write_atomic_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.fs.write_atomic_stream(rel, kind, feed)
    }

    /// Create one workspace file from caller-fed chunks, only where nothing
    /// has its name: an entry already at the path is
    /// [`ChanError::PathAlreadyExists`] before the body streams, and the
    /// complete, synced body takes the name by a rename that refuses an
    /// existing destination, so an entry that appeared meanwhile is kept
    /// and the answer is `PathAlreadyExists` too. A folder moved or replaced
    /// while the body streamed publishes nothing and is
    /// [`ChanError::WriteConflict`]. Budget and UTF-8 policy are a new
    /// file's.
    pub fn create_atomic_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.fs.create_atomic_stream(rel, kind, feed)
    }

    /// Judge the regular file at `rel` for a replace that publishes after
    /// its body streams ([`FileJudgment`](crate::FileJudgment)). A symlink or a special file is
    /// [`ChanError::SpecialFile`], a directory is the error
    /// `not a file: <rel>`, a missing file is [`ChanError::NotFound`]; a
    /// file this process cannot open is refused too.
    pub fn judge_file(&self, rel: &str) -> Result<crate::FileJudgment> {
        self.fs.judge_file(rel)
    }

    /// Whether `rel` still names the file `judgment` judged, unwritten (the
    /// same file, length and modification time), and if so that file's stat
    /// and the SHA-256 of exactly its bytes. It writes nothing and never
    /// judges the file anew.
    ///
    /// [`JudgedLook::Live`] only when the path, resolved as
    /// [`judge_file`](Self::judge_file) resolves it, names the judged file,
    /// unwritten, and the file is read whole through one handle opened
    /// without following a link and checked to be that file: its stats before
    /// and after the read agree in length and modification time, and a look
    /// at the name after the read finds the identity the look before it
    /// found, change time included. `stat` is that handle's stat and
    /// `sha256` the digest of the raw bytes read (no UTF-8 check).
    ///
    /// [`JudgedLook::Moved`] for every other state of the name: another
    /// file, the judged file with another length or modification time, no
    /// file, a symlink, a directory, a folder on the way gone, or a file
    /// written while it was read. A lost root is its error, never a moved
    /// file. An I/O failure that prevents an answer is the error, and so is
    /// a file over [`RECOVERY_RECORD_LIMIT`], the bound of
    /// [`look`](Self::look).
    pub fn judged_look(&self, rel: &str, judgment: &crate::FileJudgment) -> Result<JudgedLook> {
        self.fs.judged_look(rel, judgment)
    }

    /// [`write_atomic_stream`](Self::write_atomic_stream), judged: the file
    /// is judged before the body streams and replaced only while it is still
    /// that file, unwritten ([`commit_staged_judged`](Self::commit_staged_judged));
    /// anything else at the path by then is kept and the write is
    /// [`ChanError::WriteConflict`].
    pub fn write_atomic_stream_judged<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.fs.write_atomic_stream_judged(rel, kind, feed)
    }

    /// Open one regular file for synchronous reads of at most [`BINARY_STREAM_CHUNK_SIZE`] bytes on the caller's thread.
    pub fn read_bytes_bounded(&self, rel: &str) -> Result<BoundedFileReader> {
        self.fs.read_bytes_bounded(rel)
    }

    /// Open one regular file and read the byte window `[start, start+len)`
    /// synchronously in chunks of at most [`BINARY_STREAM_CHUNK_SIZE`] bytes
    /// on the caller's thread.
    /// Both bounds are clamped against the open handle's size, so a window
    /// past EOF streams nothing rather than erroring; the effective window
    /// is reported by `BoundedFileReader::slice`. Serves HTTP range reads,
    /// which is why clamping (not rejection) is the contract: the route
    /// decides satisfiability, this layer guarantees bytes-match-framing.
    pub fn read_bytes_bounded_slice(
        &self,
        rel: &str,
        start: u64,
        len: u64,
    ) -> Result<BoundedFileReader> {
        self.fs.read_bytes_bounded_slice(rel, start, len)
    }

    /// Read raw bytes from a file relative to the workspace root. No
    /// editable-text gate: callers like image previews need binary
    /// reads. The path must resolve to a regular file under the
    /// workspace root; symlinks, FIFOs, sockets, and devices are
    /// rejected.
    pub fn read(&self, rel: &str) -> Result<Vec<u8>> {
        self.fs.read(rel)
    }

    /// Sniff whether `rel` is editable text by *content*. Reads up to
    /// `fs_ops::TEXT_SNIFF_BYTES` and applies `fs_ops::looks_like_text`.
    /// This is the fall-back arm of the editable-text gate (and the
    /// file browser's kind resolver): it is what lets the editor open
    /// `.zshrc`, `*.service`, `Kconfig`, and other extensionless /
    /// odd-suffix text files that the path-only `fs_ops::is_editable_text`
    /// refuses. Returns false on any I/O error or non-regular file: a
    /// file we cannot sample stays non-editable.
    pub fn sniff_is_text(&self, rel: &str) -> bool {
        self.fs.sniff_is_text(rel)
    }

    /// Read UTF-8 text. Errors if the file isn't editable text (by
    /// extension or content sniff) or isn't a regular file.
    pub fn read_text(&self, rel: &str) -> Result<String> {
        self.fs.read_text(rel)
    }

    /// Read UTF-8 text and return the file's stat alongside the
    /// content. The stat is taken from the open file handle (fstat)
    /// so the returned mtime corresponds to the bytes returned, with
    /// no second-syscall race window. Pair with `write_text_if_unchanged`
    /// for optimistic-concurrency editor saves.
    pub fn read_text_with_stat(&self, rel: &str) -> Result<(String, FileStat)> {
        self.fs.read_text_with_stat(rel)
    }

    /// Open a disk document once. Through [`TEXT_WRITE_LIMIT`] this returns
    /// the exact UTF-8 bytes and their open-handle stat after checking EOF,
    /// size, modification time and change time as in the chunked read.
    /// For larger files the caller can release any path lock before
    /// checking the text gate or streaming from the same handle.
    pub fn read_cold_text(&self, rel: &str) -> Result<crate::ColdTextRead> {
        self.fs.read_cold_text(rel)
    }

    /// Read at most `max_bytes` of UTF-8 text from the start of a file,
    /// behind the editable-text gate `read_text_with_stat` applies, and
    /// return it with the file's stat, taken from the open handle. The read
    /// stops at `max_bytes` or at the size that stat reports, whichever is
    /// smaller, so bytes the file gains after the open are not read, and a
    /// file shorter at the read than its stat gives the bytes it holds. A cut
    /// that falls inside a multibyte character goes back to that
    /// character's first byte. Only the bytes read are validated: an invalid
    /// one among them is the error `read_text_with_stat` returns, and bytes
    /// past the cut are neither read nor validated. The stat's `size` is the
    /// whole file's, so a caller knows its text was cut when that size passes
    /// `max_bytes`.
    pub fn read_text_with_stat_bounded(
        &self,
        rel: &str,
        max_bytes: usize,
    ) -> Result<(String, FileStat)> {
        self.fs.read_text_with_stat_bounded(rel, max_bytes)
    }

    /// Read one UTF-8 page from `offset` within a file, with its open-handle
    /// stat. The offset is a byte position and must start a character. The
    /// read uses at most `max_bytes` including up to three preceding bytes to
    /// check that boundary, so nonzero offsets require a cap of at least seven.
    /// A page at or beyond the file's end is empty and still carries its stat.
    pub fn read_text_with_stat_bounded_from(
        &self,
        rel: &str,
        max_bytes: usize,
        offset: u64,
    ) -> Result<(String, FileStat)> {
        self.fs
            .read_text_with_stat_bounded_from(rel, max_bytes, offset)
    }

    /// Stream UTF-8 text in chunks and include the open-handle stat.
    /// Returns early with `Ok(())` when the callback returns false,
    /// which lets HTTP callers stop disk reads after the client
    /// disconnects without treating it as a storage failure.
    pub fn read_text_with_stat_chunked<F>(
        &self,
        rel: &str,
        chunk_size: usize,
        on_event: F,
    ) -> Result<()>
    where
        F: FnMut(TextReadEvent<'_>) -> bool,
    {
        self.fs
            .read_text_with_stat_chunked(rel, chunk_size, on_event)
    }

    /// Look at the file `rel` names, for a caller that must decide what it
    /// is while a write's outcome is not known, or prove it synced before
    /// dropping its own copy. It never follows a final symlink and never
    /// blocks on a FIFO, and answers one of four things ([`Look`]):
    ///
    /// - `Absent`: the open, or the look by name, answered not-found.
    /// - `NoLook`: the file changed between the look's two stats, or a stat
    ///   failed because the mount or the root does not answer; no read at
    ///   all, so the caller changes nothing and looks again later.
    /// - `CannotBeRead`: every other failure, with its error and the stat
    ///   when one was had.
    /// - `Present`: through one handle, its stat, every byte, its stat
    ///   again, the two agreeing in length, modification and change time;
    ///   the raw bytes (no UTF-8 check), their SHA-256, that stat, and the
    ///   handle kept for [`crate::LookedFile::sync_as_read`].
    ///
    /// The two stats see a write only through what it moves. A write in
    /// place that keeps the file's length and lands within the same tick of
    /// the file system's clock as the file's last change moves neither the
    /// modification time nor the change time, so a look that such a write
    /// falls inside answers `Present`, with bytes from before the write,
    /// after it, or a mix of the two.
    ///
    /// A look reads at most [`RECOVERY_RECORD_LIMIT`], whatever the transfer
    /// ceiling is: a document session holds only a text whose record fits
    /// that, so a look reads every text a session can hold. A larger file
    /// cannot be read.
    pub fn look(&self, rel: &str) -> Look {
        self.fs.look(rel)
    }

    /// Look at the file `rel` names as one side of a choice, for a caller
    /// that names the file by its bytes or, where they are not text, by its
    /// stat and the words the editable-text read
    /// ([`read_text_with_stat`](Self::read_text_with_stat)) fails it with,
    /// and that may later judge or stream the very file it looked at. It
    /// never follows a final symlink, never blocks on a FIFO and checks the
    /// root first, as [`look`](Self::look) does, and answers one of six
    /// things ([`DiskSide`]):
    ///
    /// - `Absent` and `NoLook`, as `look` answers them.
    /// - `Refused`: refused before any byte was read; an entry that is not
    ///   a regular file is told from its metadata with nothing opened.
    /// - `Inaccessible`: a regular file whose open or read failed.
    /// - `Within`: a regular file within [`RECOVERY_RECORD_LIMIT`], read
    ///   whole through one handle between two stats of it that agree in its
    ///   identity (node, length, modification and change time), so no
    ///   answer holds bytes of two files; the handle, its folder's and the
    ///   identity are kept.
    /// - `Past`: a regular file past that bound, opened and not read at
    ///   all, the handle and its identity kept for the one stream that
    ///   reads it later.
    ///
    /// A side that is not text carries the words the editable-text read
    /// gives the same entry ([`DiskSide::words`]), whether a file at a name
    /// typed as nothing is text decided from its first bytes as read, with
    /// no second open, so a name built from them is the one that read's
    /// failure built; a side past the bound has the fixed words
    /// `larger than the look's bound`. As for `look`, a write in place that
    /// keeps the length and lands within one tick of the file system's
    /// clock moves neither time and is not seen.
    pub fn classify_side(&self, rel: &str) -> DiskSide {
        self.fs.classify_side(rel)
    }

    /// Atomically write UTF-8 text. Editable-text gate applies.
    /// Refuses to write through a path whose final component is a
    /// non-regular file (symlink, device, FIFO, socket); the user
    /// must remove the existing entry first if they intend to
    /// replace it.
    pub fn write_text(&self, rel: &str, content: &str) -> Result<()> {
        self.fs.write_text(rel, content)
    }

    /// [`write_text`](Self::write_text) for a caller that must know, when
    /// the write fails, whether the file may hold its text. A failure
    /// carries the error `write_text` answers for the same run and a
    /// [`Published`] status:
    ///
    /// - [`Published::No`]: nothing of this write can be at the name. The
    ///   gates and the preflight, the temporary's creation, body and sync,
    ///   and the looks at the root and the folder just before the
    ///   publication all fail before the publication call.
    /// - [`Published::Unknown`]: the name may hold this write's text. Every
    ///   failure of the publication call, a rename over whatever has the
    ///   name that never refuses it as taken, and every failure after it:
    ///   the folder's sync, the root's check, the final stat.
    ///
    /// A success syncs the file's folder and nothing above it, as
    /// `write_text` does, so a caller that made the folders above syncs
    /// them itself.
    pub fn write_text_reported(
        &self,
        rel: &str,
        content: &str,
    ) -> std::result::Result<(), WriteFailure> {
        self.fs.write_text_reported(rel, content)
    }

    /// Create `rel` as a new text file with `content`. Editable-text gate
    /// applies. Refuses with `PathAlreadyExists` when anything has the name
    /// by the time the file takes it, including an entry that appeared after
    /// the caller's own existence check, and leaves that entry untouched:
    /// an empty file is made by an exclusive create, and content is written
    /// beside the target and published by a rename that refuses an existing
    /// destination, so no reader sees a part of it.
    pub fn create_file(&self, rel: &str, content: &str) -> Result<()> {
        self.fs.create_text_new(rel, content)
    }

    /// [`create_file`](Self::create_file) into the folder `rel` names,
    /// which must already exist, with no folder made: the same look at the
    /// name and editable-text gate, publish step, root look, exclusive
    /// create of an empty file and create-new publication of content, and
    /// the same answers, all in that folder, opened once. Each claims its
    /// name only while the path still names that folder, an empty file as
    /// content's publication does: where it names another folder or none,
    /// nothing is made and the answer is the write conflict. A folder
    /// missing on the way is [`ChanError::NotFound`] naming the folder
    /// `rel` names (`not found: <folder>`), with nothing made.
    pub fn create_file_in_existing(&self, rel: &str, content: &str) -> Result<()> {
        self.fs.create_text_in_existing(rel, content)
    }

    /// [`create_file_in_existing`](Self::create_file_in_existing) for a
    /// caller that must know, when the create fails, whether the name may
    /// hold anything of it. A failure carries the error
    /// `create_file_in_existing` answers for the same run and a
    /// [`Published`] status:
    ///
    /// - [`Published::No`]: nothing of this create can be at the name. The
    ///   look at the name and the editable-text gate, the folder's open, the
    ///   publish step, content's temporary, body and sync, and the looks at
    ///   the root and the folder just before the name is claimed (their
    ///   `WriteConflict` where the path names another folder or none) all
    ///   fail before the claim; and a claim that finds the name taken, by
    ///   the exclusive create of an empty file or by content's publication,
    ///   is refused with nothing exposed (`PathAlreadyExists`, which always
    ///   carries `No`).
    /// - [`Published::Unknown`]: the name may hold this create's file. Every
    ///   other failure of the claim, among them an empty file's exclusive
    ///   create refused otherwise, since an open that creates can fail
    ///   after it made the entry, and a copy into place whose destination
    ///   another writer took before the copy was proved (`WriteConflict`);
    ///   and every failure after it: content's folder sync, the root's
    ///   check.
    ///
    /// A `WriteConflict` alone therefore says nothing about publication;
    /// the status does. A success with content syncs the file's folder and
    /// nothing above it, as `create_file_in_existing` does; an empty file
    /// is made by its exclusive create alone, with no folder synced.
    pub fn create_file_in_existing_reported(
        &self,
        rel: &str,
        content: &str,
    ) -> std::result::Result<(), WriteFailure> {
        self.fs.create_text_in_existing_reported(rel, content)
    }

    /// Optimistic-concurrency write: succeeds only when the file's
    /// current mtime (nanoseconds) matches `expected_mtime_ns`. The
    /// editor pairs this with `read_text_with_stat`: it reads
    /// (content, stat), the user edits, then it writes back with
    /// `expected_mtime_ns = stat.mtime_ns`. If the file changed under
    /// the editor (another process, another pane), the write fails
    /// with `ChanError::WriteConflict` and the editor can prompt to
    /// reload, merge, or overwrite.
    ///
    /// Why nanoseconds: most filesystems chan runs on (ext4, xfs,
    /// APFS, btrfs) expose nanosecond mtime. Two saves landing within
    /// the same wall-clock second produce identical second-resolution
    /// mtimes; an editor saving on top of an autosave from a tool a
    /// few hundred ms earlier would silently win. Ns resolution
    /// catches that. On filesystems that only carry seconds (FAT,
    /// some SMB mounts), `mtime_ns` is the seconds value times 1e9
    /// and the check degrades gracefully.
    ///
    /// Conventions for `expected_mtime_ns`:
    ///   - `None` + missing file: create, only where no file is by the
    ///     rename: a file another writer put at the path after the check
    ///     keeps its name, and the write is `WriteConflict` naming its
    ///     time.
    ///   - `None` + existing file: `WriteConflict`. The caller did
    ///     not know a file was there; treating that as a silent
    ///     overwrite would be the bug we're trying to prevent.
    ///   - `Some(m)` + current mtime_ns == m: write, subject to
    ///     `expected_disk` below.
    ///   - any other case: `WriteConflict { current_mtime_ns }`.
    ///
    /// A matching mtime is not on its own proof that the disk is
    /// untouched. A filesystem timestamp does not advance on every
    /// write, so an external edit landing inside the window the token
    /// names carries the token's own value, and the equality test
    /// reads it as "nothing changed". `expected_disk` closes that:
    /// callers that know which bytes they last observed pass them, and
    /// a matching mtime is verified against the disk rather than
    /// trusted. Bytes that differ, or a disk that cannot be read to
    /// check, are a `WriteConflict` instead of a silent overwrite.
    /// Callers holding no such belief pass `None` and get the mtime
    /// test alone.
    ///
    /// Residual race: with a token, between the check and the atomic
    /// rename, another writer can land. The window is small (one read at
    /// most between the two) and the next watcher event will surface the
    /// foreign change so the editor can re-prompt. Callers that need
    /// stronger semantics must serialize at a higher level.
    pub fn write_text_if_unchanged(
        &self,
        rel: &str,
        expected_mtime_ns: Option<i64>,
        expected_disk: Option<&str>,
        content: &str,
    ) -> Result<()> {
        self.fs
            .write_text_if_unchanged(rel, expected_mtime_ns, expected_disk, content)
    }

    /// [`write_text_if_unchanged`](Self::write_text_if_unchanged) for a
    /// caller that must know, when the write fails, whether the file may
    /// hold its text. Success answers the file's stat, taken after the
    /// write. A failure carries its error and a [`Published`] status:
    ///
    /// - [`Published::No`]: nothing of this write can be at the name. The
    ///   gates and the preflight, the compare-and-swap's refusal
    ///   (`WriteConflict`), the temporary's creation, body and sync, and the
    ///   looks at the root and the folder just before the publication
    ///   (their `WriteConflict`) all fail before the publication call; and
    ///   a create (no `expected_mtime_ns`) whose name another entry took by
    ///   that call is refused by it with nothing exposed (`WriteConflict`).
    /// - [`Published::Unknown`]: the name may hold this write's text. Every
    ///   other failure of the publication call, a replacing rename's
    ///   included, and every failure after it: a sync, the root's check,
    ///   the final stat.
    ///
    /// A `WriteConflict` alone therefore says nothing about publication;
    /// the status does.
    pub fn write_text_if_unchanged_reported(
        &self,
        rel: &str,
        expected_mtime_ns: Option<i64>,
        expected_disk: Option<&str>,
        content: &str,
    ) -> std::result::Result<FileStat, WriteFailure> {
        self.fs
            .write_text_if_unchanged_reported(rel, expected_mtime_ns, expected_disk, content)
    }

    /// [`publish_staged_text_judged`](Self::publish_staged_text_judged)
    /// with no staged write: `text` is checked as there, staged in a new
    /// temporary beside the file as
    /// [`stage_atomic_stream`](Self::stage_atomic_stream) stages a text body
    /// (its gates and preflight, whose refusal is [`Published::No`]), and
    /// published over the judged file with the same guarantees and answers.
    pub fn write_text_judged_reported(
        &self,
        rel: &str,
        judgment: crate::FileJudgment,
        text: &str,
    ) -> std::result::Result<FileStat, WriteFailure> {
        self.fs.write_text_judged_reported(rel, judgment, text)
    }

    /// Atomically write raw bytes. Text-class targets still require
    /// valid UTF-8 so a binary upload cannot later be rendered by
    /// the editor as markdown or source text. Same special-file
    /// refusal as `write_text`.
    pub fn write_bytes(&self, rel: &str, content: &[u8]) -> Result<()> {
        self.fs.write_bytes(rel, content)
    }

    /// Atomically publish raw bytes only if the destination is absent.
    ///
    /// Returns `PathAlreadyExists` on collision without replacing the entry,
    /// including an entry that took the name while the bytes were written.
    /// Applies the path sandbox, transfer ceiling, and editable-text UTF-8
    /// gate. Works on a filesystem without the no-replace rename or hard
    /// links too, where the bytes are copied into an exclusively created
    /// file and a reader can see them while they are copied.
    pub fn create_bytes(&self, rel: &str, content: &[u8]) -> Result<()> {
        self.fs.create_bytes(rel, content)
    }

    /// Read a symbolic link's stored target without resolving or opening it.
    ///
    /// The link itself must be inside the capability sandbox. Its target may
    /// be dangling or outside that sandbox; the returned path is inert data
    /// for archive headers and must not be used to bypass facade resolution.
    pub fn read_link_contents(&self, rel: &str) -> Result<std::path::PathBuf> {
        self.fs.read_link_contents(rel)
    }

    /// True iff the path resolves under the workspace and refers to a
    /// regular file. Matches the gate `read` / `read_text` apply,
    /// so a `true` return is a strong signal that a read will
    /// succeed.
    pub fn exists(&self, rel: &str) -> bool {
        self.fs.exists(rel)
    }

    /// True iff the path resolves under the workspace and refers to a
    /// directory (not a symlink, which `lstat` reports as non-directory).
    /// `resolve_link` uses it to route a link that points at a folder to
    /// the file browser instead of the text editor.
    pub fn is_dir(&self, rel: &str) -> bool {
        self.fs.is_dir(rel)
    }

    /// True iff every component of `rel`, from the root down, is listed byte
    /// for byte by the directory above it. On a case-insensitive volume a
    /// lookup finds a file under any spelling of its name or of a directory
    /// above it, while each listing holds only the spelling the directory
    /// stores, so this is what tells a stale spelling from the file after a
    /// case-only rename of the file or of any directory on its path. On a
    /// case-sensitive volume it is true exactly when the path exists,
    /// whatever its type. Reads each directory on the path once, the root
    /// alone for a path at the root; a directory that cannot be listed
    /// answers false.
    pub fn parent_lists_name(&self, rel: &str) -> bool {
        ListedNames::new(self.fs.dir()).lists(rel) == Some(true)
    }

    /// Per-path answers to whether [`Self::list_tree_filtered_unified`]
    /// lists a path as a file, read from the disk with no walk; see
    /// [`ListedFiles`] for what each answer reads.
    pub fn listed_files(&self) -> ListedFiles {
        ListedFiles::new(self)
    }

    /// Stat the path using `lstat` semantics (so a symlink reports
    /// as such, not as its target). Refuses paths that escape the
    /// workspace root through a mid-path symlink. Sidecar drafts have
    /// their own file root and are not valid workspace-relative paths.
    pub fn stat(&self, rel: &str) -> Result<FileStat> {
        self.fs.stat(rel)
    }

    /// One-level directory listing. Use `list_tree` for the
    /// recursive variant. Skips workspace-internal noise (`.chan/`,
    /// `.git/`) at the top level and drops atomic-write temporaries and
    /// special entries (FIFOs, sockets, devices) at every level. Symlinks
    /// stay visible to the browser and are classified by the server-side
    /// wire view.
    /// Errors with `ListingTooLarge` past `LIST_DIR_LIMIT`.
    ///
    /// Per-entry errors (a vanished entry mid-iteration, a
    /// permission denied on stat) are logged at warn and the entry
    /// is skipped rather than aborting the listing. Without the log
    /// the editor's tree view would silently miss entries and the
    /// user has no signal anything went wrong; with it, the issue
    /// shows up in `tracing` output and the indexer / status surface
    /// can act on the count later if needed.
    pub fn list(&self, rel: &str) -> Result<Vec<DirEntry>> {
        self.fs.list(rel)
    }

    /// Recursive walk of the whole workspace tree.
    pub fn list_tree(&self) -> Result<Vec<TreeEntry>> {
        fs_ops::list_tree(self.root())
    }

    /// Alias of `list_tree` for chan-llm's MCP tools. It walks only the
    /// user root; sidecar drafts are not terminal or MCP file paths.
    pub fn list_tree_unified(&self) -> Result<Vec<TreeEntry>> {
        self.list_tree()
    }

    /// [`Workspace::list_tree_unified`] that stops at the next walked entry
    /// once `cancel` is set, returning [`ChanError::Cancelled`].
    pub fn list_tree_unified_cancelable(
        &self,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<TreeEntry>> {
        fs_ops::list_tree_cancelable(self.root(), cancel)
    }

    /// Subtree variant of `list_tree`: walk only the descendants of
    /// `prefix` instead of the entire workspace. Returned `TreeEntry.path`
    /// values stay relative to the workspace root, so the caller sees the
    /// same shape as `list_tree`. The prefix entry itself is included
    /// (file: one entry; directory: that directory plus its descendants).
    ///
    /// Same gates as the rest of the Workspace API: `resolve_safe_strict`
    /// rejects `..` traversal and mid-path symlinks pointing outside
    /// the workspace. A non-existent prefix returns `Ok(vec![])` rather
    /// than an error, so model-driven `list_files(prefix=...)` calls
    /// gracefully report an empty listing for typos instead of
    /// surfacing a hard failure.
    ///
    /// Performance: walks only the requested subtree, so on a workspace
    /// with hundreds of thousands of files a narrow prefix returns
    /// promptly. Use `list_tree` when the caller actually wants the
    /// whole workspace.
    pub fn list_tree_prefix(&self, prefix: &str) -> Result<Vec<TreeEntry>> {
        self.list_tree_prefix_cancelable(prefix, None)
    }

    /// [`Workspace::list_tree_prefix`] that stops at the next walked entry
    /// once `cancel` is set, returning [`ChanError::Cancelled`].
    fn list_tree_prefix_cancelable(
        &self,
        prefix: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<TreeEntry>> {
        let resolved = fs_ops::resolve_safe_strict(self.root(), prefix)?;
        fs_ops::list_tree_prefix_cancelable(self.root(), &resolved, cancel)
    }

    /// Subtree variant of `list_tree_unified`. A legacy `.Drafts/...`
    /// prefix is ordinary user content, not a sidecar draft path.
    pub fn list_tree_prefix_unified(&self, prefix: &str) -> Result<Vec<TreeEntry>> {
        self.list_tree_prefix_unified_cancelable(prefix, None)
    }

    /// [`Workspace::list_tree_prefix_unified`] that stops at the next walked
    /// entry once `cancel` is set, returning [`ChanError::Cancelled`].
    pub fn list_tree_prefix_unified_cancelable(
        &self,
        prefix: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<TreeEntry>> {
        self.list_tree_prefix_cancelable(prefix.trim_matches('/'), cancel)
    }

    /// Filtered counterpart of `list_tree_unified`. Applies the
    /// per-workspace `WalkFilter` so blocklisted dirs (`node_modules/`,
    /// `target/`, `venv/`, ...) are excluded, matching the index and
    /// the File Browser spine. The graph layer uses this so the
    /// semantic graph does not surface dependency trees as nodes. The
    /// raw `list_tree_unified` stays unfiltered for the editor's
    /// on-demand open-inside-a-noisy-dir path.
    ///
    /// [`ListedFiles`] answers, path by path and with no walk, whether this
    /// lists a path as a file: a change to what this walk enters or lists
    /// is a change to what it must answer, and its tests compare the two.
    pub fn list_tree_filtered_unified(&self) -> Result<Vec<TreeEntry>> {
        self.list_tree_filtered_unified_cancelable(None)
    }

    /// [`Workspace::list_tree_filtered_unified`] that stops at the next walked
    /// entry once `cancel` is set, returning [`ChanError::Cancelled`].
    pub fn list_tree_filtered_unified_cancelable(
        &self,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<TreeEntry>> {
        let policy = self.scope_policy();
        #[cfg(any(test, feature = "test-hooks"))]
        let limit = listing_limit_test_hooks::tree_walk_limit(self);
        #[cfg(not(any(test, feature = "test-hooks")))]
        let limit = fs_ops::LIST_TREE_LIMIT;
        fs_ops::list_tree_scoped_cancelable(self.root(), &policy, limit, cancel)
    }

    /// Filtered counterpart of `list_tree_prefix_unified`, still rooted
    /// only at user content. A legacy `.Drafts/...` is an ordinary prefix.
    pub fn list_tree_prefix_filtered_unified(&self, prefix: &str) -> Result<Vec<TreeEntry>> {
        let trimmed = prefix.trim_matches('/');
        let resolved = fs_ops::resolve_safe_strict(self.root(), trimmed)?;
        let policy = self.scope_policy();
        fs_ops::list_tree_prefix_scoped(self.root(), &resolved, &policy)
    }

    /// Create directory `rel` inside the sandbox.
    pub fn create_dir(&self, rel: &str) -> Result<()> {
        self.fs.create_dir(rel)
    }

    /// Create directory `rel`, which must not exist yet, with the folders
    /// above it as needed. An entry of any kind at `rel`, there before the
    /// call or made meanwhile, is kept and the answer is
    /// [`ChanError::PathAlreadyExists`]; only the leaf is made by an
    /// exclusive `mkdir`, so a directory another writer made is never
    /// adopted. A folder on the way that cannot be made, because a file has
    /// its name for instance, is that error, never `PathAlreadyExists`.
    pub fn create_dir_new(&self, rel: &str) -> Result<()> {
        self.fs.create_dir_new(rel)
    }

    /// The folders above `rel` that a create there would need, by a look
    /// through the workspace's root that makes nothing: the deepest folder
    /// above `rel` that exists ([`MissingFolders::existing`], `""` for the
    /// root, which always does) and those between it and `rel` that are
    /// missing, shallowest first. `rel`'s own last component is not looked
    /// at. Each is workspace-relative, its components joined by `/`.
    ///
    /// A folder exists where it resolves to a directory as the facade's own
    /// writes resolve it: a directory, or a symlink inside the root to one.
    /// A name a look that follows no link does not find is missing, and so
    /// is every folder below it. Anything else on the way (a file, a
    /// symlink that leads nowhere or out of the root, a special file) is an
    /// error, never a missing folder: the error
    /// [`stage_atomic_stream`](Self::stage_atomic_stream) answers for that
    /// path, on Unix `Not a directory` for a file, a special file or a link
    /// to a file, `File exists` for a link that leads nowhere, and
    /// [`ChanError::SymlinkEscape`] for a link out of the root. The answer
    /// is one look at one moment: ordering it with the calls that make or
    /// remove those folders is the caller's, under its own lock.
    pub fn missing_folders(&self, rel: &str) -> Result<MissingFolders> {
        self.fs.missing_folders(rel)
    }

    /// Make the folder `rel` in the folder above it, which must already
    /// exist, by one exclusive `mkdir` through that folder's handle, and
    /// answer it as the caller's ([`MadeFolder::Made`]) only where that
    /// `mkdir` made it. Nothing else is made: no folder above it
    /// (a missing one is [`ChanError::NotFound`] naming it, `not found:
    /// <folder>`, and the caller makes the shallower folder first) and no
    /// temporary in it.
    ///
    /// The [`OwnedFolder`] holds the path and the folder's identity, read
    /// through the same handle right after the `mkdir`. A name the `mkdir`
    /// finds taken confers nothing: a directory there, or a symlink inside
    /// the root to one, is [`MadeFolder::AlreadyADirectory`]; any other
    /// entry, a symlink out of the root included, is
    /// [`ChanError::PathAlreadyExists`] naming `rel`, as
    /// [`create_dir_new`](Self::create_dir_new) answers a taken leaf.
    ///
    /// Before the `mkdir`, as before `create_dir_new` makes its leaf, the
    /// publish step runs and the root path must still name the root the
    /// call resolved; then, as before a staged write's publication, the
    /// path must still name the folder above as the handle the `mkdir` goes
    /// through. Where either does not, nothing is made anywhere and the
    /// answer is the root's loss, or the write conflict where the root is
    /// not lost. What stays open is the step between those looks and the
    /// `mkdir`, as for a publication. No folder is synced, the new one and
    /// the one above it included.
    ///
    /// The identity is read after the `mkdir`, so a program that replaces
    /// the fresh empty folder in between has its folder recorded as the
    /// caller's; [`remove_owned_folder`](Self::remove_owned_folder) only
    /// ever removes an empty directory with that identity.
    pub fn make_folder(&self, rel: &str) -> Result<MadeFolder> {
        self.fs.make_folder(rel)
    }

    /// Take back a folder [`make_folder`](Self::make_folder) made: remove
    /// it by one nonrecursive `rmdir` through the handle of the folder
    /// above it, only while its path names there a directory with the
    /// identity `owned` holds and that directory is empty. Anything else is
    /// kept untouched, and [`FolderRemoval::Kept`] says why: nothing has
    /// the path any more, another entry has the name, the folder holds an
    /// entry, or the root's check, the look or the removal failed. Nothing
    /// is ever removed recursively. Removing a chain of owned folders
    /// deepest first, and stopping at the first one kept
    /// ([`FolderRemoval::is_removed`]), is the caller's.
    pub fn remove_owned_folder(&self, owned: &OwnedFolder) -> FolderRemoval {
        self.fs.remove_owned_folder(owned)
    }

    /// Soft-delete a file or directory: move it into the per-workspace
    /// trash. `trash_list` / `trash_restore` / `trash_purge` /
    /// `trash_empty` operate on the trash. Expired entries are
    /// GC'd lazily on `Workspace::open` and on every `trash_*` call;
    /// retention is `TRASH_RETENTION_SECS` (30 days at v1).
    ///
    /// Accepted: regular files and real directories (recursively;
    /// the foot-gun guard against recursive delete is satisfied by
    /// the soft-delete + restore path). Rejected with `SpecialFile`:
    /// symlinks, FIFOs, sockets, char/block devices. Users who
    /// really want those gone can `rm` them out-of-band.
    pub fn remove(&self, rel: &str) -> Result<()> {
        let rel_path = self.rel(rel)?;
        // The graph and index keys, and the trash label, use the validated
        // spelling: a caller's `notes/` or `./a.md` names the same path but
        // matches none of the keys it was stored under.
        let rel_key = fs_ops::rel_path_text(&rel_path);
        let rel = rel_key.as_str();
        // cap-std lstat: TOCTOU-free type check. The subsequent
        // trash::move_into still operates path-based (it has to
        // bridge into the trash dir which lives outside the cap-std
        // Workspace sandbox), so the rename itself has a small residual
        // TOCTOU window. The damage if exploited is "wrong file
        // goes to trash" - recoverable via `trash_restore`.
        let meta = self
            .fs
            .dir()
            .symlink_metadata(&rel_path)
            .map_err(ChanError::from)?;
        let ft = meta.file_type();
        let is_dir = ft.is_dir();
        let is_regular_file = ft.is_file() && !ft.is_symlink();
        let abs = self.entry.root_path.join(&rel_path);
        if !(is_dir || is_regular_file) {
            return Err(ChanError::SpecialFile {
                kind: describe_cap_file_kind(&ft).to_string(),
                path: abs,
            });
        }
        // Snapshot every editable-text path under `rel` BEFORE the
        // trash move so the search index has a deterministic delete
        // set. After the move the source paths are gone and a walk
        // would miss them. Non-editable files (images, PDFs) aren't
        // in BM25 / the vector store, so they're skipped here; the
        // graph cleanup below clears their inbound edges via the
        // prefix delete.
        let indexed_paths = self.collect_indexed_paths_for_remove(&abs, rel, is_dir);
        let _ = trash::sweep_expired(&self.paths.trash, TRASH_RETENTION_SECS);
        trash::move_into(&self.paths.trash, &abs, rel, is_dir)?;
        // Best-effort post-move cleanup. The user-visible operation
        // (file disappears, restorable from trash) has already
        // succeeded; failures here would only leave stale rows that
        // the next reindex sweeps away, so they're logged not
        // returned. Order: graph first (a stale BM25 hit pointing at
        // a node-less path is recoverable when the user clicks
        // through; a stale graph row pointing at a no-longer-indexed
        // file is the cosmetic ghost).
        self.cleanup_after_remove(rel, &indexed_paths);
        Ok(())
    }

    /// Soft-delete `rel` only while it is an empty regular file, judged by
    /// the file the removal takes, not by an earlier look at the path. The
    /// caller holds whatever lock orders its own writes to the path.
    ///
    /// A path that is missing is `NotFound`; one that holds a directory, a
    /// special file or a file with bytes in it is kept. An empty file is
    /// first moved aside, by a rename that refuses an existing name, to a
    /// private name in its folder that nothing lists or indexes, so no
    /// program that opens the path from then on reaches it. The moved file
    /// is then judged by its own handle: still an empty regular file, it
    /// goes to the trash recorded under its name; otherwise (another program
    /// wrote to it after the look, in place or by putting a new file at the
    /// path) it goes back to its name, by a rename that refuses an existing
    /// name, and is kept. When another file took the name while it was
    /// aside, it is kept beside that name instead, under the first free
    /// `<stem> copy<ext>` name, and nothing at the name is touched.
    ///
    /// `before_return` runs once, before a file moved aside goes back to its
    /// name or beside it (found filled, or refused by the trash): a caller
    /// that noted the removal for the watcher withdraws that note there, so
    /// the file's return reads as a create by whoever filled it, not as the
    /// caller's write.
    ///
    /// What this cannot see is a program that holds the file open from
    /// before the move and writes to it after the moved file's look: that
    /// text goes to the trash with the file, where `trash_restore` gets it
    /// back.
    pub fn remove_if_empty(&self, rel: &str, before_return: impl FnOnce()) -> Result<EmptyRemoval> {
        let rel_path = self.rel(rel)?;
        let rel_key = fs_ops::rel_path_text(&rel_path);
        let rel = rel_key.as_str();
        let dir = self.fs.dir();
        let meta = match dir.symlink_metadata(&rel_path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(ChanError::NotFound(format!("not found: {rel}")));
            }
            Err(error) => return Err(fs_ops::map_cap_err(error, &rel_path)),
        };
        let file_type = meta.file_type();
        if !file_type.is_file() || file_type.is_symlink() || meta.len() > 0 {
            return Ok(EmptyRemoval::Kept);
        }
        #[cfg(any(test, feature = "test-hooks"))]
        empty_removal_hooks::run(
            &self.root().join(&rel_path),
            empty_removal_hooks::Step::Looked,
        );
        let aside = match self.fs.move_aside(&rel_path) {
            Ok(aside) => aside,
            Err(MoveRefused::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(ChanError::NotFound(format!("not found: {rel}")));
            }
            Err(MoveRefused::Io(error)) => return Err(fs_ops::map_cap_err(error, &rel_path)),
            Err(refused) => return Err(refused.into_error(rel)),
        };
        #[cfg(any(test, feature = "test-hooks"))]
        empty_removal_hooks::run(
            &self.root().join(&rel_path),
            empty_removal_hooks::Step::MovedAside,
        );
        let moved_is_empty = dir
            .symlink_metadata(&aside)
            .is_ok_and(|meta| meta.file_type().is_file() && !meta.file_type().is_symlink())
            && dir
                .open(&aside)
                .and_then(|file| file.metadata())
                .is_ok_and(|meta| meta.is_file() && meta.len() == 0);
        if !moved_is_empty {
            before_return();
            return self.put_back(&aside, &rel_path, rel);
        }
        let abs = self.entry.root_path.join(&rel_path);
        let indexed_paths = self.collect_indexed_paths_for_remove(&abs, rel, false);
        let _ = trash::sweep_expired(&self.paths.trash, TRASH_RETENTION_SECS);
        if let Err(error) = trash::move_into(
            &self.paths.trash,
            &self.entry.root_path.join(&aside),
            rel,
            false,
        ) {
            // Nothing in it, but a file left aside is out of sight.
            before_return();
            let _ = self.put_back(&aside, &rel_path, rel);
            return Err(error);
        }
        self.cleanup_after_remove(rel, &indexed_paths);
        Ok(EmptyRemoval::Removed)
    }

    /// Return a file [`Workspace::remove_if_empty`] moved aside to `rel_path`,
    /// or beside it when another file took that name meanwhile.
    fn put_back(&self, aside: &Path, rel_path: &Path, rel: &str) -> Result<EmptyRemoval> {
        let place = self.fs.put_back(aside, rel_path).map_err(|error| {
            ChanError::io_with_context(
                error,
                format!(
                    "{rel} was moved aside to {} and could not be put back",
                    aside.display()
                ),
            )
        })?;
        #[cfg(any(test, feature = "test-hooks"))]
        empty_removal_hooks::run(
            &self.root().join(rel_path),
            empty_removal_hooks::Step::PutBack,
        );
        Ok(match place {
            PutBack::AtName => EmptyRemoval::Kept,
            PutBack::Beside(beside) => EmptyRemoval::KeptBeside(beside),
        })
    }

    /// Walk the (still-present) target of a `remove` and collect
    /// the editable-text paths the search index needs to drop. For
    /// a single file this collapses to `[rel]` when editable; for a
    /// directory it walks the subtree, applying the same `.git/` /
    /// `.chan/` filter as the rest of the crate.
    fn collect_indexed_paths_for_remove(
        &self,
        abs: &std::path::Path,
        rel: &str,
        is_dir: bool,
    ) -> Vec<String> {
        if !is_dir {
            return if fs_ops::is_indexable_text(rel) {
                vec![rel.to_string()]
            } else {
                Vec::new()
            };
        }
        // Filtered so we don't waste time collecting paths under
        // `node_modules/` etc. that were never indexed in the first
        // place; symmetric with the filtered index/graph build.
        let policy = self.scope_policy();
        fs_ops::indexable_rel_files(&self.entry.root_path, abs, &policy)
            .map(|(rel_path, _)| rel_path)
            .collect()
    }

    /// Drop graph rows and search-index entries for a path that
    /// `remove` just trashed. Best-effort: `graph()` / `index()` may
    /// not be initialized yet (a remove on a never-opened workspace), or
    /// the underlying store may transiently fail. We log and move on;
    /// the next reindex is the safety net.
    fn cleanup_after_remove(&self, rel: &str, indexed_paths: &[String]) {
        match self.graph() {
            Ok(g) => {
                if let Err(e) = g.forget_under(rel) {
                    tracing::warn!(rel, ?e, "remove: graph forget_under failed");
                }
            }
            Err(e) => {
                tracing::warn!(rel, ?e, "remove: graph unavailable, skipping cleanup");
            }
        }
        if indexed_paths.is_empty() {
            return;
        }
        match self.index() {
            Ok(idx) => {
                if let Err(e) = idx.forget_many(indexed_paths) {
                    tracing::warn!(
                        rel,
                        count = indexed_paths.len(),
                        ?e,
                        "remove: index forget_many failed",
                    );
                }
            }
            Err(e) => {
                tracing::warn!(rel, ?e, "remove: index unavailable, skipping cleanup");
            }
        }
    }

    /// List trashed entries for this workspace, most-recent-first.
    pub fn trash_list(&self) -> Result<Vec<TrashEntry>> {
        let _ = trash::sweep_expired(&self.paths.trash, TRASH_RETENTION_SECS);
        trash::list(&self.paths.trash)
    }

    /// Restore a trashed entry to its original path. Errors with
    /// `TrashOccupied` if the destination already exists; the caller
    /// can rename the live entry first or `trash_purge` the trash
    /// entry to give up.
    ///
    /// After the filesystem restore lands, the graph and search
    /// index are repopulated for every editable-text path that came
    /// back (`remove` cleared them on the way into trash, so this is
    /// the symmetric step). Cleanup of stale entries is best-effort
    /// for the same reason as in `remove`: the trash op already
    /// succeeded from the user's view, and a missed re-index falls
    /// back to the next reindex pass.
    pub fn trash_restore(&self, id: &str) -> Result<()> {
        let _ = trash::sweep_expired(&self.paths.trash, TRASH_RETENTION_SECS);
        let restored = trash::restore(
            &self.paths.trash,
            self.root(),
            &self.fs.canonical_root(),
            id,
        )?;
        self.reindex_after_restore(&restored);
        Ok(())
    }

    /// Walk the freshly-restored target and feed every editable-text
    /// path back into the graph + search index. Best-effort: a
    /// failure here leaves the file on disk but absent from indexes,
    /// which the next reindex rebuilds. We don't propagate the error
    /// because the user's intent ("undo my delete") already
    /// succeeded at the filesystem level.
    fn reindex_after_restore(&self, restored: &trash::RestoredEntry) {
        let abs = self.entry.root_path.join(&restored.rel_path);
        let is_dir = restored.is_dir;
        if !is_dir {
            if !fs_ops::is_indexable_text(&restored.rel_path) {
                return;
            }
            if let Err(e) = self.index_file(&restored.rel_path) {
                tracing::warn!(rel = %restored.rel_path, ?e, "restore: index_file failed");
            }
            return;
        }
        // Filtered so restoring a directory that happens to contain a
        // `node_modules/` / `target/` subtree does not re-index a
        // dependency tree the index deliberately excludes.
        let policy = self.scope_policy();
        for (rel_path, _) in fs_ops::indexable_rel_files(&self.entry.root_path, &abs, &policy) {
            if let Err(e) = self.index_file(&rel_path) {
                tracing::warn!(rel = %rel_path, ?e, "restore: index_file failed");
            }
        }
    }

    /// Permanently delete a single trash entry.
    pub fn trash_purge(&self, id: &str) -> Result<()> {
        let _ = trash::sweep_expired(&self.paths.trash, TRASH_RETENTION_SECS);
        trash::purge_one(&self.paths.trash, id)
    }

    /// Permanently delete every trash entry for this workspace except the
    /// ones holding the only copy of a file, which stay until purged by id
    /// with `trash_purge`. The report counts both.
    pub fn trash_empty(&self) -> Result<TrashEmptyReport> {
        trash::purge_all(&self.paths.trash)
    }

    // ---- drafts ----
    //
    // Workspace drafts live in the metadata-key sidecar, beside their
    // own flat trash. They are not paths through the workspace root.

    /// Sidecar drafts directory. May not exist until the first create.
    pub fn drafts_dir(&self) -> &std::path::Path {
        match &self.draft_store {
            WorkspaceDraftStore::Ready(store) => store.drafts_dir(),
            WorkspaceDraftStore::Refused(_) => &self.paths.drafts,
        }
    }

    fn draft_store(&self) -> Result<&crate::DraftStore> {
        match &self.draft_store {
            WorkspaceDraftStore::Ready(store) => Ok(store),
            WorkspaceDraftStore::Refused(error) => {
                Err(ChanError::Io(format!("draft store unavailable: {error}")))
            }
        }
    }

    /// Persistent identity of a draft in this workspace generation. From
    /// then on this Workspace's draft lifecycles take the name to hold the
    /// ID read ([`Self::try_begin_draft_lifecycle`]).
    pub fn draft_id(&self, name: &str) -> Result<String> {
        self.ensure_root_available()?;
        let id = self.draft_store()?.draft_id(name)?;
        self.draft_operations.observe_id(name, &id);
        Ok(id)
    }

    /// Draft-only capability facade, tied to this Workspace's lifetime.
    /// It opens lazily because an untouched workspace has no `Drafts/`.
    pub fn draft_files(&self) -> Result<&crate::DraftFiles> {
        self.ensure_root_available()?;
        self.draft_store()?;
        if let Some(files) = self.draft_files.get() {
            return Ok(files);
        }
        let opened = crate::DraftFiles::open(self.drafts_dir(), self.transfer_max_bytes())?;
        let _ = self.draft_files.set(opened);
        Ok(self
            .draft_files
            .get()
            .expect("a draft facade was installed"))
    }

    /// Pin a named draft and this Workspace for one read or mutation.
    ///
    /// A draft whose lifecycle is closing and can still reopen (a promotion,
    /// a discard, a recovery's keep) is [`ChanError::BusyDraft`]: the same
    /// request can be retried. A retired lifetime, a missing or replaced
    /// marker, or a name held by another lifetime is
    /// [`ChanError::StaleDraft`]: the draft has to be fetched again.
    pub fn pin_draft(self: &std::sync::Arc<Self>, name: &str, id: &str) -> Result<crate::DraftPin> {
        let actual = match self.draft_id(name) {
            Ok(actual) => actual,
            Err(ChanError::NotFound(_)) => return Err(crate::draft_files::stale_draft(name)),
            Err(error) => return Err(error),
        };
        if actual != id {
            return Err(crate::draft_files::stale_draft(name));
        }
        self.draft_operations.pin(self.clone(), name, id)
    }

    /// Exclude new writers and drain existing ones before a lifecycle move.
    /// The server settles live authority while it owns the returned guard.
    ///
    /// Pins get five seconds to end; past that the draft reopens and the
    /// answer is [`ChanError::BusyDraft`], as it is at once while another
    /// lifecycle of the same lifetime is closing. A retired lifetime, a
    /// missing or replaced marker, or a name held by another lifetime is
    /// [`ChanError::StaleDraft`].
    pub fn begin_draft_lifecycle(
        self: &std::sync::Arc<Self>,
        name: &str,
        id: &str,
    ) -> Result<crate::DraftLifecycle> {
        let actual = match self.draft_id(name) {
            Ok(actual) => actual,
            Err(ChanError::NotFound(_)) => return Err(crate::draft_files::stale_draft(name)),
            Err(error) => return Err(error),
        };
        if actual != id {
            return Err(crate::draft_files::stale_draft(name));
        }
        self.draft_operations.begin(self.clone(), name, id)
    }

    /// [`begin_draft_lifecycle`](Self::begin_draft_lifecycle) for a step
    /// that holds other locks, so it can neither wait nor touch a file: it
    /// answers from this Workspace's memory alone. The marker is the
    /// caller's to look at, before ([`draft_id`](Self::draft_id) or
    /// [`plan_promotion`](Self::plan_promotion)) and again where the draft
    /// is published or removed.
    ///
    /// `Ok(None)` while a pin is live or another lifecycle of this lifetime
    /// is closing, with nothing changed, so the caller can let its locks go
    /// and try again. [`ChanError::StaleDraft`] when chan retired this
    /// lifetime (a discard, a promotion, a retired lifecycle), whatever
    /// drafts took the name since, or when the name's gate holds another
    /// lifetime that is not retired: pinned, closing or idle. Otherwise the
    /// draft takes no new pin until the returned guard is retired or
    /// dropped.
    ///
    /// The gate a name holds is the lifetime this Workspace last saw in its
    /// marker, through `draft_id`, `plan_promotion`, a create, a proven
    /// keep or a pin. Where the name has no gate, or its gate is retired, a
    /// lifetime it never saw is taken as asked: that is the caller's look
    /// at the marker to prove. A caller that skips the look and asks for an
    /// ID the draft no longer has holds the name closing, so the live
    /// draft's pins are stale until that caller's publication finds the
    /// marker changed and its guard is dropped. A lifetime removed outside
    /// chan is never retired here, so once its successor is retired a try
    /// for it can take the lifecycle again in the same way.
    pub fn try_begin_draft_lifecycle(
        self: &std::sync::Arc<Self>,
        name: &str,
        id: &str,
    ) -> Result<Option<crate::DraftLifecycle>> {
        self.draft_operations.try_begin(self.clone(), name, id)
    }

    /// Create the draft `name` whole in the sidecar, its primary file
    /// `primary_leaf` seeded with `content`, and return its lifetime ID. The
    /// draft is built outside the drafts directory and published by one
    /// rename, so no reader lists it before its marker and primary exist. A
    /// name already taken, or taken while the draft is built, is
    /// `PathAlreadyExists`.
    pub fn create_draft(&self, name: &str, primary_leaf: &str, content: &str) -> Result<String> {
        self.ensure_root_available()?;
        let id = self
            .draft_store()?
            .create_draft(name, primary_leaf, content)?;
        self.ensure_root_available()?;
        let id = id.expect("a workspace draft store writes a lifetime marker");
        self.draft_operations.observe_id(name, &id);
        Ok(id)
    }

    /// Keep `content`, the text of a document whose file is gone, as the
    /// draft `name` with the primary file `primary_leaf`, for a caller about
    /// to remove the only other copy of that text. The only draft this takes
    /// as holding the text is one this workspace object published through
    /// this method, which a later call under the name syncs again instead of
    /// making a second; a draft found on disk is never proof, also when it
    /// holds this very text, and its name is `PathAlreadyExists`.
    ///
    /// [`RecoveredDraft::Proven`](crate::RecoveredDraft::Proven) is the draft
    /// holding `content` with every sync of this call returned success and,
    /// after the last of them, the draft's directory, marker and primary
    /// found at their names to be the very ones synced, each file unwritten
    /// since it was read;
    /// [`RecoveredDraft::Unproven`](crate::RecoveredDraft::Unproven) is a
    /// sync that failed or a name that changed meanwhile, so the text is not
    /// known to be durable. An error publishes nothing. A write to the draft
    /// through the draft file facade ([`Self::draft_files`]) after the call's
    /// last look is not ordered with it, nor with what the caller removes
    /// next.
    pub fn keep_recovered_draft(
        &self,
        name: &str,
        primary_leaf: &str,
        content: &str,
    ) -> Result<crate::RecoveredDraft> {
        self.ensure_root_available()?;
        let kept = self
            .draft_store()?
            .keep_recovered(name, primary_leaf, content)?;
        // An unproven draft may no longer be what has the name.
        if let crate::RecoveredDraft::Proven { id } = &kept {
            self.draft_operations.observe_id(name, id);
        }
        Ok(kept)
    }

    /// Stage the file `side`'s look opened as a recovered original that
    /// `note` describes, for a caller about to drop that side for another
    /// text, refusing more than `cap` bytes (the caller's transfer ceiling,
    /// [`Self::transfer_max_bytes`]). `side` is [`Self::classify_side`]'s
    /// answer for a regular file, within the look's bound or past it;
    /// anything else is the error, naming why.
    ///
    /// The side is streamed from its first byte through the look's own
    /// handle, never through its name, into a private stage beside the
    /// drafts, which gets the draft's lifetime marker, `original.bin` with
    /// the side's bytes and `draft.md` naming the note and their length and
    /// SHA-256; each file is synced, read back and closed, and the stage is
    /// sealed. No lock of the draft store is held meanwhile, so a keep
    /// ([`Self::keep_recovered_draft`]) never waits behind a stream.
    ///
    /// A side past `cap` by the look's stat, or that grows while it is
    /// streamed, is [`ChanError::WriteTooLarge`]. One whose handle no longer
    /// has the look's identity (node, length, modification and change time),
    /// or, read whole by the look, whose bytes are not the look's, changed
    /// while it was copied: [`ChanError::WriteConflict`]. Either way nothing
    /// is staged and the side is not written. Dropping the answer without
    /// publishing it ([`Self::publish_recovered_original`]) removes the
    /// stage.
    pub fn stage_recovered_original(
        &self,
        side: &DiskSide,
        note: &str,
        cap: u64,
    ) -> Result<crate::StagedOriginal> {
        self.ensure_root_available()?;
        self.draft_store()?.stage_original(side, note, cap)
    }

    /// Publish `stage` as the draft `name`, for a caller about to drop the
    /// side it holds, and say whether this call proved it durable, as
    /// [`Self::keep_recovered_draft`] proves a text. The draft store's locks
    /// are held for the remembered reuse, the publication, its syncs and its
    /// last look alone.
    ///
    /// A name this workspace object published through this method for an
    /// equal original (the same note, length and SHA-256), whose draft still
    /// holds the very directory and files its stage made, unwritten, makes
    /// no second draft: it is synced and proven again under its remembered
    /// ID, and `stage` is removed. Otherwise the stage's directory is
    /// published whole by the filesystem's no-replace rename or not at all.
    /// A name taken by anything else, a changed draft of this method's
    /// included, is `PathAlreadyExists` with `stage` kept whole, so the
    /// caller can publish it under the next name. A filesystem without that
    /// rename is [`ChanError::NoReplaceUnsupported`], with nothing made at
    /// the name and `stage` removed.
    ///
    /// [`RecoveredDraft::Proven`](crate::RecoveredDraft::Proven) and
    /// [`RecoveredDraft::Unproven`](crate::RecoveredDraft::Unproven) mean
    /// what they mean for a kept text: a sync that failed or a name that
    /// changed after the publication is `Unproven`, never a collision.
    pub fn publish_recovered_original(
        &self,
        stage: &mut crate::StagedOriginal,
        name: &str,
    ) -> Result<crate::RecoveredDraft> {
        self.ensure_root_available()?;
        let kept = self.draft_store()?.publish_original(stage, name)?;
        // An unproven draft may no longer be what has the name.
        if let crate::RecoveredDraft::Proven { id } = &kept {
            self.draft_operations.observe_id(name, id);
        }
        Ok(kept)
    }

    /// Create an empty draft directory with its lifetime marker in the
    /// sidecar, leaving the user root alone. Until a primary file exists in
    /// it the draft lists as broken, so production creates a draft through
    /// [`Self::create_draft`]; tests use this to build a draft in any state.
    pub fn create_draft_dir(&self, name: &str) -> Result<DraftRef> {
        self.ensure_root_available()?;
        let created = self.draft_store()?.create_draft_dir(name)?;
        self.ensure_root_available()?;
        // The store answers no lifetime ID, so the marker it wrote is read.
        if let Ok(id) = self.draft_store()?.draft_id(name) {
            self.draft_operations.observe_id(name, &id);
        }
        Ok(created)
    }

    /// Enumerate drafts. Sorted by name. Empty when the drafts
    /// directory does not exist yet. Skips stray non-directory
    /// entries silently.
    pub fn list_drafts(&self) -> Result<Vec<DraftRef>> {
        self.draft_store()?.list()
    }

    /// Inspect drafts and report non-fatal problems that should be
    /// surfaced on workspace boot.
    pub fn draft_preflight(&self) -> Result<Vec<drafts::DraftIssue>> {
        match &self.draft_store {
            WorkspaceDraftStore::Ready(store) => store.preflight(),
            WorkspaceDraftStore::Refused(error) => Ok(vec![drafts::DraftIssue {
                name: String::new(),
                message: format!("draft store unavailable: {error}"),
                source: None,
            }]),
        }
    }

    /// Inspect a draft before save or discard.
    pub fn inspect_draft(&self, name: &str) -> Result<drafts::DraftInspection> {
        self.draft_store()?.inspect(name)
    }

    /// Move a draft to its dedicated flat sidecar trash. The lifetime its
    /// marker held just before is retired in this Workspace: a discard that
    /// succeeded removed whatever had the name, and a lifetime ID never
    /// comes back, so a try for it is stale from then on.
    pub fn discard_draft(&self, name: &str) -> Result<()> {
        let store = self.draft_store()?;
        let discarded = store.draft_id(name).ok();
        store.discard(name)?;
        if let Some(id) = discarded {
            self.draft_operations.observe_absent(name, &id);
        }
        Ok(())
    }

    /// Discard a broken sidecar draft without a client-held lifetime ID.
    /// The store checks the marker again under its mutation lock, so a
    /// healthy draft cannot be removed through this recovery path. Each
    /// call closes the name under a lifetime of its own, which it retires,
    /// so a later broken draft at the name is discarded as this one was.
    pub fn discard_broken_draft(self: &std::sync::Arc<Self>, name: &str) -> Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static BROKEN_DISCARDS: AtomicU64 = AtomicU64::new(0);
        match self.draft_id(name) {
            Err(ChanError::DraftBroken { .. }) => {}
            Ok(_) | Err(ChanError::NotFound(_)) => {
                return Err(crate::draft_files::stale_draft(name));
            }
            Err(error) => return Err(error),
        }
        let token = format!(
            "<broken-{}>",
            BROKEN_DISCARDS.fetch_add(1, Ordering::Relaxed)
        );
        let mut lifecycle = self.draft_operations.begin(self.clone(), name, &token)?;
        lifecycle.workspace().draft_store()?.discard_broken(name)?;
        lifecycle.retire();
        Ok(())
    }

    /// Promote a draft into the workspace root with no-clobber semantics.
    /// The caller chooses a file path. A lone primary becomes that file;
    /// a draft with companions moves into a directory named after the
    /// chosen file's stem, preserving its internal relative links.
    ///
    /// This is the calls of a promotion in order on the caller's thread:
    /// [`plan_promotion`](Self::plan_promotion) for the lifetime the draft
    /// has now, [`stage_promotion`](Self::stage_promotion),
    /// [`publish_promotion`](Self::publish_promotion) with the fallback
    /// allowed ([`PublishArm::AllowFallback`]),
    /// [`settle_promotion`](Self::settle_promotion) and
    /// [`retire_promoted_draft`](Self::retire_promoted_draft). The draft
    /// store's serial is held while the draft is scanned and while it is
    /// retired, and not while its bytes are copied, so nothing here keeps
    /// another promotion, a discard or a writer of the same draft out in
    /// between: that is the caller's draft lifecycle
    /// ([`begin_draft_lifecycle`](Self::begin_draft_lifecycle)), held
    /// across this call. Without it the calls still refuse what they find
    /// changed (a draft written while it was copied, a marker that holds
    /// another lifetime at the publication or at the retirement), and two
    /// promotions of one draft can both publish. The target's parent is
    /// opened from the workspace's root handle, so a link that leaves the
    /// root is refused as every workspace operation refuses one, and the
    /// promotion works only through that handle; the parent's path is
    /// opened from the root handle again before anything is placed and
    /// before the draft is retired. Each opening first looks that the root
    /// path still names that handle, so a root moved or replaced meanwhile
    /// keeps the draft and takes back what was placed. A promotion that
    /// fails answers the root's loss first, as a write does; with the root
    /// in place, a root path that names another directory than the handle
    /// is the write conflict.
    ///
    /// A draft that changed after it was copied is kept, live, rather than
    /// retired ([`PromotionRetirement::KeptChanged`]), and the answer is
    /// still the report of the target, which holds the copy published.
    pub fn promote_draft(
        &self,
        name: &str,
        target_rel: &str,
    ) -> Result<drafts::DraftPromoteReport> {
        let plan = self.plan_promotion_of(name, None, target_rel)?;
        let staged = self.stage_promotion(plan, &|| false)?;
        let published = match self.publish_promotion(staged, PublishArm::AllowFallback) {
            Ok(published) => published,
            // The stage is removed here, as its guard drops.
            Err(PromotionRefusal::Failed { error, staged: _ }) => return Err(error),
            Err(PromotionRefusal::NeedsShared(staged)) => {
                return Err(ChanError::NoReplaceUnsupported {
                    path: self.root().join(staged.plan().target_path()),
                })
            }
        };
        let settled = self.settle_promotion(published)?;
        match self.retire_promoted_draft(settled)? {
            PromotionRetirement::Retired(report)
            | PromotionRetirement::KeptChanged { report, .. } => Ok(report),
        }
    }

    /// Pick the smallest unused `untitled-N` name under the drafts
    /// directory. Returns `"untitled"` on the first call (no
    /// `untitled` dir exists); `"untitled-1"` if `untitled` is taken;
    /// `"untitled-2"` if both are taken; etc. The server composes a
    /// tagged draft-root path for the primary file. Race-window note: two concurrent
    /// callers can both observe the same gap and race on
    /// `create_draft_dir`; the loser's `create_draft_dir` errors
    /// with `AlreadyExists` and the caller can retry.
    pub fn next_untitled_draft_name(&self) -> Result<String> {
        self.draft_store()?.next_untitled_name()
    }

    // ---- session blobs ----
    //
    // Per-window opaque JSON owned by the host (window/pane
    // layout, active tabs, scroll positions). chan-workspace stores
    // bytes; the host decides the schema. Hosts (chan-server's session
    // routes) go through these instead of writing blob files, so the
    // atomic-write and key rules live in one place.

    /// Atomically write `content` to the session bucket under
    /// `key`. Bucket dir is created on first call.
    pub fn put_session(&self, key: &str, content: &[u8]) -> Result<()> {
        crate::blob::put(&self.paths.sessions, key, content)
    }

    /// Read a session blob; returns `Ok(None)` when missing.
    pub fn get_session(&self, key: &str) -> Result<Option<Vec<u8>>> {
        crate::blob::get(&self.paths.sessions, key)
    }

    /// Sorted flat session keys for this workspace.
    pub fn list_sessions(&self) -> Result<Vec<String>> {
        crate::blob::list(&self.paths.sessions)
    }

    /// Idempotent delete; missing key is `Ok(())`.
    pub fn delete_session(&self, key: &str) -> Result<()> {
        crate::blob::delete(&self.paths.sessions, key)
    }

    /// Write one markdown note per `Contact` into `dir` (workspace-
    /// relative; created if missing). Each note carries nested
    /// `chan: { kind: contact }` frontmatter so downstream consumers
    /// (graph builder, editor `@` picker) can classify it without a
    /// separate index. Path collisions are handled per `opts`:
    /// either skipped or overwritten.
    ///
    /// The import is [`plan_contacts_import`](Self::plan_contacts_import),
    /// then [`create_dir`](Self::create_dir) of the plan's folder, which
    /// makes its missing ancestors too, then
    /// [`apply_contact`](Self::apply_contact) of each note in input order.
    /// A folder name the sandbox refuses, or a folder that cannot be made,
    /// is the import's error, before any note is written. Result paths are
    /// spelled as the plan spells them, so a folder given as `./Contacts`
    /// or `a//b` answers `Contacts/...` or `a/b/...`. One bad contact does
    /// not abort the batch; per-file errors land in the returned
    /// `ImportSummary` as `Failed`, among them every note left once another
    /// program removes the folder the import made.
    pub fn import_contacts(
        &self,
        dir: &str,
        contacts: Vec<crate::contacts::Contact>,
        opts: crate::contacts::ImportOpts,
    ) -> Result<crate::contacts::ImportSummary> {
        self.import_contacts_with(dir, contacts, opts, &crate::progress::NoProgress)
    }

    /// `import_contacts` plus a `ProgressCallback`. Fires one
    /// `ProgressStage::Import` event per contact once the folder is made,
    /// just before that contact's note is looked at and written, so the
    /// event carries no outcome: `current` counts from 0 through the input
    /// vec, `total` is its length, and the label is the contact's display
    /// name, or its note's path where the name is empty. No event follows
    /// the last contact.
    pub fn import_contacts_with(
        &self,
        dir: &str,
        contacts: Vec<crate::contacts::Contact>,
        opts: crate::contacts::ImportOpts,
        progress: &dyn crate::progress::ProgressCallback,
    ) -> Result<crate::contacts::ImportSummary> {
        crate::contacts::import::run(self, dir, contacts, opts, progress)
    }

    /// Work out an import of `contacts` into `dir` with nothing made and
    /// nothing held, for a caller that applies each note on its own
    /// ([`apply_contact`](Self::apply_contact)) under its own admission.
    ///
    /// The folder is validated as any workspace path is and spelled as
    /// [`fs_ops::rel_path_text`] spells it, `""` for the root (an empty or
    /// all-`/` `dir`); a name the sandbox refuses is the error, and nothing
    /// else is. Each note, in input order, has its path from the slug
    /// allocator: the contact's own name whatever has it, or for a second
    /// contact of one name a `" (N)"` suffix that nothing had in the batch
    /// or on disk when the plan looked. Its body is rendered with one
    /// `imported_at` for the whole plan.
    /// [`PlannedContact::replaces`](crate::contacts::PlannedContact::replaces) says
    /// whether something had the contact's own name when the plan looked
    /// and the import may overwrite. The looks are `stat`s: an entry of
    /// any kind has a name, and a link is not followed.
    pub fn plan_contacts_import(
        &self,
        dir: &str,
        contacts: Vec<crate::contacts::Contact>,
        opts: crate::contacts::ImportOpts,
    ) -> Result<crate::contacts::ContactsPlan> {
        crate::contacts::import::plan(self, dir, contacts, opts)
    }

    /// Apply note `index` of `plan`: one look at its name and one write,
    /// reporting no progress. A create makes no folder.
    ///
    /// - A contact's own name that something has now: `Skipped` with
    ///   reason `"exists"` when the plan's import may not overwrite;
    ///   otherwise [`write_text`](Self::write_text) over it, `Overwrote`.
    ///   A replacement writes through `write_text`, which makes the folders
    ///   above its path, so a folder another program removes between the
    ///   look and the write is made again for it.
    /// - Any other note (a free name, or a suffix, whatever has it now):
    ///   [`create_file_in_existing`](Self::create_file_in_existing),
    ///   `Wrote`. An entry that has the name by the create is kept and the
    ///   note is `Skipped` with reason `"exists"`; a folder missing by then
    ///   is that note's `Failed`, with nothing made.
    /// - Any other error of the write is `Failed`, naming the contact by
    ///   its display name. An `index` past the plan's notes is `Failed`
    ///   with an empty name.
    pub fn apply_contact(
        &self,
        plan: &crate::contacts::ContactsPlan,
        index: usize,
    ) -> crate::contacts::ImportOutcome {
        crate::contacts::import::apply(self, plan, index)
    }

    /// Rename one path inside the sandbox, rewriting no links (see
    /// `rename_with_link_rewrite`).
    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.fs.rename(from, to)
    }

    /// Validate a rename and distinguish a free destination from another
    /// name for the source. An unrelated entry refuses the rename.
    pub fn preflight_rename(&self, from: &str, to: &str) -> Result<RenameDestination> {
        self.fs.preflight_rename(from, to)
    }

    /// Plan the rename of `from` to `to` ([`RenamePlan`]), changing nothing
    /// on disk or in the rename log, for
    /// [`rename_planned`](Self::rename_planned) to issue later. In this
    /// order:
    ///
    /// - the checks of [`preflight_rename`](Self::preflight_rename),
    ///   requiring the class `expected` names (`None` requires none), their
    ///   answers standing: a destination inside the source is
    ///   `DestinationInsideSource`, a missing source `NotFound`, a source
    ///   that is neither a regular file nor a folder `SpecialFile`, a
    ///   destination that holds anything but the source
    ///   `PathAlreadyExists(to)`, another class the write conflict with no
    ///   time;
    /// - unless the two paths are the same path or a folder is renamed onto
    ///   another spelling of itself, where [`rename`](Self::rename) runs no
    ///   write preflight, that preflight's two read-only refusals, taken as
    ///   looks and in its order: a read-only file at the destination's name
    ///   (`path is read-only: <path>`), then the read-only folder that holds
    ///   it (`destination directory is read-only: <folder>`), both `Io`;
    /// - the source, recorded as [`copy_source`](Self::copy_source) records
    ///   one;
    /// - the folder that holds the destination's name, which must exist: a
    ///   missing one is `NotFound` naming it (`not found: <folder>`), and
    ///   nothing is made; its identity is recorded;
    /// - unless the two paths are the same path, the walk of a folder source
    ///   that [`rename_with_link_rewrite`](Self::rename_with_link_rewrite)
    ///   takes before it renames: the same entries and spelling, bounded at
    ///   [`fs_ops::LIST_TREE_LIMIT`] entries (`ListingTooLarge`), with
    ///   `cancelled` asked with each walked entry (`Cancelled` on a yes), and
    ///   each entry it cannot read counted ([`RenamePlan::unread`]);
    /// - unless the two paths are the same path, for a folder source, one
    ///   listing of the trash for the deletes in the folder or under it that
    ///   have not finished ([`RenamePlan::unsettled`]), with `cancelled`
    ///   asked before each trash entry (`Cancelled` on a yes), a trash that
    ///   cannot be listed being the error.
    ///
    /// No folder and no probe temporary is made, no handle is held once it
    /// returns, and no mutex of this crate is taken. Neither step takes or
    /// checks a path lock: keeping the plan true until its rename is the
    /// caller's.
    pub fn plan_rename(
        &self,
        from: &str,
        to: &str,
        expected: Option<RenameDestination>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<RenamePlan> {
        self.plan_rename_with_limit(from, to, expected, cancelled, fs_ops::LIST_TREE_LIMIT)
    }

    fn plan_rename_with_limit(
        &self,
        from: &str,
        to: &str,
        expected: Option<RenameDestination>,
        cancelled: &dyn Fn() -> bool,
        limit: usize,
    ) -> Result<RenamePlan> {
        let look = self.fs.plan_rename(from, to, expected)?;
        let from_canon = canonical_posix(from);
        let to_canon = canonical_posix(to);
        let (renamed, entries, unread, unsettled) = if look.is_noop() {
            (Vec::new(), 0, 0, Vec::new())
        } else if look.is_folder() {
            let from_rel = self.rel(&from_canon)?;
            let tree =
                self.walk_rename_tree(&from_canon, &to_canon, &from_rel, limit, cancelled)?;
            let mut renamed: Vec<(String, String)> = tree.pairs.into_iter().collect();
            renamed.sort();
            if renamed.is_empty() {
                renamed.push((from_canon.clone(), to_canon.clone()));
            }
            let unsettled =
                trash::unfinished_under(&self.paths.trash, &self.fs, &from_canon, cancelled)?;
            (renamed, tree.entries, tree.unread, unsettled)
        } else {
            (
                vec![(from_canon.clone(), to_canon.clone())],
                1,
                0,
                Vec::new(),
            )
        };
        Ok(RenamePlan {
            look,
            from: from_canon,
            to: to_canon,
            renamed,
            entries,
            unread,
            unsettled,
        })
    }

    /// Issue the rename `plan` planned, answering true when the entry was
    /// renamed and false for a verified no-op, as the checked rename of
    /// [`rename`](Self::rename) answers. In this order:
    ///
    /// - the checks of [`preflight_rename`](Self::preflight_rename),
    ///   requiring the class the plan found, their answers standing: a source
    ///   gone is `NotFound`, a destination taken `PathAlreadyExists(to)`,
    ///   another class [`ChanError::WriteConflict`] with no time;
    /// - the same path is false;
    /// - the source must still be what the plan recorded (a file the same and
    ///   unwritten, a folder the same), else the write conflict with no time;
    /// - the folder that holds the destination's name must be the folder the
    ///   plan recorded: a missing one is `NotFound` naming it, another one
    ///   the same write conflict;
    /// - the rename, committed as `rename` commits it, so a destination
    ///   taken meanwhile is kept and the answer is `PathAlreadyExists(to)`.
    ///
    /// No write preflight runs: what the plan looked at (a read-only folder,
    /// a read-only file at a name that is the source's) is not looked at
    /// again, so a mode changed since the plan leaves the system's answer to
    /// the rename to stand. It reads no file, walks nothing, syncs nothing
    /// and leaves the rename log as it was. On a filesystem with the native
    /// no-replace rename it also makes no folder and no temporary and takes
    /// no mutex of this crate: its one write is the rename, and a refused one
    /// has made nothing. Where the rename falls back, a file moves through a
    /// private name and a folder under the process-wide fallback lock.
    /// Recording what moved is the caller's, from [`RenamePlan::renamed`],
    /// where the rename answered true.
    pub fn rename_planned(&self, plan: &RenamePlan) -> Result<bool> {
        self.fs.rename_planned(&plan.look)
    }

    /// Record renames that happened, and answer their link rewrite
    /// ([`RewritePlan`]). `renamed` holds the plans whose
    /// [`rename_planned`](Self::rename_planned) answered true, in the order
    /// they were renamed, each taken as given.
    ///
    /// Under one hold of the rename log's mutex, every pair of each plan's
    /// [`RenamePlan::renamed`] is redirected into the log in that order (an
    /// old path whose new path a later pair moves maps to the later one's),
    /// the log is persisted once, its file synced, a failure logged and not
    /// answered, and the answer is made from the log as it then stands. With
    /// no pair nothing is written. A poisoned mutex is taken as it is.
    ///
    /// This is all a rename records: the index, the graph, the sidecar stores
    /// and the drafts are told nothing, and no file of the workspace is read.
    /// Its cost grows with the log's size times the pairs and ends in the log
    /// file's sync. No plan's source may be at or under another's, which
    /// nothing here checks: a plan of a folder holds the files that were
    /// under it when it was planned, so a file an earlier plan moved out of
    /// it would still be among its pairs.
    pub fn record_renames(&self, renamed: &[&RenamePlan]) -> RewritePlan {
        let mut log = self
            .rename_log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut recorded = false;
        for plan in renamed {
            for (old, new) in plan.renamed() {
                redirect(&mut log, old, new);
                recorded = true;
            }
        }
        if recorded {
            if let Err(e) = persist_rename_log(&self.paths.graph_dir, &log) {
                tracing::warn!(
                    ?e,
                    "failed to persist rename_log after recorded renames; \
                     cross-process chain will rely on reindex to recover",
                );
            }
        }
        RewritePlan::new(
            log.clone(),
            renamed.iter().flat_map(|plan| plan.moved_files()),
        )
    }

    /// Plan the link rewrite of a move before any of its renames, and answer
    /// it ([`RewritePreview`]). `plans` are the move's plans, in the order
    /// they will be renamed, recorded nowhere. In this order:
    ///
    /// - `cancelled` is asked, a yes being [`ChanError::Cancelled`] before
    ///   anything is read: not the descriptor table, the log or the graph;
    /// - the allowance of identity pins is read once, from one snapshot of
    ///   the process's descriptor table (`fd_budget::rewrite_pin_allowance`):
    ///   the lesser of 256 and the descriptors free beyond the 64 a reindex
    ///   keeps for interactive work, none where 64 or fewer are free, and
    ///   256 where the platform reports no table;
    /// - the rename log and its revision are read together under the log's
    ///   mutex (a poisoned one taken as it is), and the mutex is let go;
    /// - the keys are every old path of the log as read and of the plans'
    ///   pairs, with the stems of the `.md` pairs: the keys a
    ///   [`RewritePlan`] recorded from that log and those plans asks the
    ///   graph about. The plans' pairs are redirected into the log as read
    ///   in one pass, `cancelled` asked before each 1024 pairs or log
    ///   entries (a yes is [`ChanError::Cancelled`]);
    /// - where there is a key, `cancelled` is asked once more just before the
    ///   checkout, then the graph's link edges into the keys are read in one
    ///   snapshot ([`GraphView::snapshot`]), one reader checkout and one read
    ///   transaction, in batches of at most 500 keys, `cancelled` asked
    ///   before each (a yes is [`ChanError::Cancelled`]); a graph that cannot
    ///   be opened, a checkout that times out or a batch that fails is the
    ///   error, and no part of the listing is answered;
    /// - the candidates are the source of each edge, taken through the log as
    ///   read (one lookup, the source itself where the log maps none), each
    ///   file a plan moves, at its old path, and each path the log as read
    ///   maps an old name to (a destination), merged by that path, their path
    ///   at planning; one whose path at planning and planned path (its path
    ///   at planning through every plan's pairs) are both not a note the
    ///   graph indexes (`.md`, `.txt`) is left out;
    /// - `live` is asked of each candidate's path at planning, a moved file's
    ///   included, and a candidate is live where it is no moved file and
    ///   `live` answers true; a moved file is not, since an item that renames
    ///   removes the session at its old path, and is pinned as below, its
    ///   answer kept for [`RewritePreview::project`], which makes it live
    ///   where none of its items renamed;
    /// - once the graph snapshot has ended, so no handle is open inside its
    ///   read transaction, each candidate's identity is taken, in the order
    ///   of the planned paths (ties by path at planning): a live candidate
    ///   takes no look and no pin, its identity being the session the caller
    ///   captured; every other candidate, a moved file and a destination
    ///   included, is judged at its path at planning, `cancelled` asked
    ///   before each look. A regular file is pinned, the judgment kept open,
    ///   while the pins taken are fewer than the allowance, and is unpinned
    ///   past it, the judgment let go at once; no entry, a folder or a
    ///   special file, and a look that fails, leave it unpinned too. Only a
    ///   pin, or a record below, uses the allowance;
    /// - on the Windows folder path (on Windows alone, where a handle open
    ///   inside a folder refuses the folder's rename), a file a folder item
    ///   of the plans moves is recorded in place of judged, while the pins
    ///   and records taken are fewer than the allowance: its folder is opened
    ///   through the root handle, the file is opened for reading without
    ///   following a link or blocking, the identity is read from that handle
    ///   (node, length, modification time and change time), a length over
    ///   [`RECOVERY_RECORD_LIMIT`] is refused before any byte is read, and at
    ///   most that limit + 1 bytes are read through the handle and hashed
    ///   (SHA-256) in chunks, `cancelled` asked before each (a yes is
    ///   [`ChanError::Cancelled`]); the handle is dropped, and the identity,
    ///   the length read and the hash are the record, which uses one of the
    ///   allowance. A refusal (no regular file, a file over the limit, an open
    ///   or a read that fails) leaves it unpinned, using none. A record is no
    ///   pin until [`RewritePreview::reopen_after_record`] reopens it;
    /// - a destination that is nothing else and not live is left out where
    ///   no regular file is at its path, and kept otherwise, a look that
    ///   fails included, for its visit to refuse.
    ///
    /// A destination is decided by the disk and `live` alone and reads no
    /// graph state: a rename is recorded without telling the graph, and a
    /// forget of its source leaves a former occupant's row at its
    /// destination, so what the graph holds at a destination or at an old
    /// name of it proves nothing. `live` is the caller's, since this crate
    /// sees no sessions. A moved file, not live at planning, is pinned while
    /// the allowance lasts and keeps its pin across its rename, so its visit
    /// compares the file planning saw at its old path, whatever another
    /// writer puts at its new one; on the Windows folder path the reopen
    /// after the renames compares it with its record instead. It changes
    /// nothing: no file, no graph row, neither the log nor its revision. Its
    /// cost is the one-pass redirect of the plans' pairs into the log, linear
    /// in the log and the pairs, then one graph statement per 500 keys, all
    /// on the one checkout, which waits at most 2 s, then one look per
    /// candidate that is not live, and a read of each recorded file; it
    /// holds at most the allowance of open handles, until the preview and
    /// its targets let them go.
    pub fn preview_rewrite(
        &self,
        plans: &[RenamePlan],
        live: &dyn Fn(&str) -> bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<RewritePreview> {
        // A planning asked past its cutoff reads nothing: not the descriptor
        // table, the log or the graph.
        if cancelled() {
            return Err(ChanError::Cancelled);
        }
        #[cfg(any(test, feature = "test-hooks"))]
        rewrite_preview_hooks::allowance_read(self);
        #[cfg(any(test, feature = "test-hooks"))]
        let allowance = rewrite_pin_hooks::allowance(self)
            .unwrap_or_else(crate::fd_budget::rewrite_pin_allowance);
        #[cfg(not(any(test, feature = "test-hooks")))]
        let allowance = crate::fd_budget::rewrite_pin_allowance();
        let (log, revision) = {
            let log = self
                .rename_log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                log.clone(),
                self.rename_log_revision.load(Ordering::Acquire),
            )
        };
        let items: Vec<PlannedItem> = plans
            .iter()
            .map(|plan| PlannedItem {
                from: plan.from.clone(),
                to: plan.to.clone(),
                pairs: plan.renamed.clone(),
                folder: plan.is_folder(),
            })
            .collect();

        // The keys of the plan `record_renames` would answer for these plans
        // over the log as read, in one pass that asks the cancel as it goes.
        let effective = redirected(&log, items.iter().flat_map(|item| &item.pairs), cancelled)?;
        let mut keys: Vec<String> = RewritePlan::new(effective, std::iter::empty())
            .augmented
            .into_keys()
            .collect();
        keys.sort();

        let mut reached: std::collections::BTreeMap<String, PlannedCandidate> =
            std::collections::BTreeMap::new();
        if !keys.is_empty() {
            // Asked again before the checkout, which can wait 2 s.
            if cancelled() {
                return Err(ChanError::Cancelled);
            }
            #[cfg(any(test, feature = "test-hooks"))]
            rewrite_preview_hooks::checkout(self);
            let edges = self.graph()?.snapshot(|snapshot| {
                let mut edges = Vec::new();
                for batch in keys.chunks(REWRITE_KEYS_PER_QUERY) {
                    if cancelled() {
                        return Err(ChanError::Cancelled);
                    }
                    #[cfg(any(test, feature = "test-hooks"))]
                    rewrite_preview_hooks::before_batch(self)?;
                    edges.extend(snapshot.edges_to(batch, &[crate::graph::EdgeKind::Link])?);
                }
                #[cfg(any(test, feature = "test-hooks"))]
                rewrite_preview_hooks::run(self, snapshot);
                Ok(edges)
            })?;
            for edge in edges {
                let now = log.get(&edge.src).cloned().unwrap_or(edge.src);
                reached.entry(now).or_default().backlink = true;
            }
        }
        for (index, plan) in plans.iter().enumerate() {
            for (old, _) in plan.moved_files() {
                reached.entry(old.clone()).or_default().moved.push(index);
            }
        }
        for destination in log.values() {
            reached.entry(destination.clone()).or_default().destination = true;
        }

        let planned = pair_moves(&items);
        let mut ordered: Vec<(String, PlannedCandidate)> = Vec::new();
        for (now, mut candidate) in reached {
            let planned_path = moved_path(&planned, &now).to_owned();
            if !fs_ops::is_indexable_text(&now) && !fs_ops::is_indexable_text(&planned_path) {
                continue;
            }
            // A moved file is asked too, its answer kept for the projection:
            // where none of its items renames, the file and its session stay
            // at `now`. It is not live here, so it is pinned within the
            // allowance, since an item that renames removes the session at
            // its old path.
            candidate.had_live = live(&now);
            candidate.live = candidate.moved.is_empty() && candidate.had_live;
            candidate.now = now;
            ordered.push((planned_path, candidate));
        }
        ordered.sort_by(|(a_planned, a), (b_planned, b)| {
            a_planned.cmp(b_planned).then_with(|| a.now.cmp(&b.now))
        });

        // Identities, in planned-path order, once the graph snapshot has
        // ended, so no handle is opened inside its read transaction.
        let folder_exception = self.folder_exception();
        let mut pins = 0;
        let mut candidates = Vec::with_capacity(ordered.len());
        for (_, mut candidate) in ordered {
            if candidate.live {
                candidate.identity = Identity::Live;
                candidates.push(candidate);
                continue;
            }
            if cancelled() {
                return Err(ChanError::Cancelled);
            }
            if folder_exception && candidate.moved.iter().any(|&item| items[item].folder) {
                if pins < allowance {
                    candidate.identity = match self.record_identity(&candidate.now, cancelled) {
                        crate::file_identity::Recorded::Kept(record) => {
                            pins += 1;
                            Identity::Recorded(record)
                        }
                        crate::file_identity::Recorded::Refused => Identity::Unpinned,
                        crate::file_identity::Recorded::Cancelled => {
                            return Err(ChanError::Cancelled)
                        }
                    };
                }
                candidates.push(candidate);
                continue;
            }
            candidate.identity = match self.fs.judge_name(&candidate.now) {
                Ok((_, crate::rooted_fs::Judged::File(judgment))) if pins < allowance => {
                    match IdentityPin::hold(self, judgment) {
                        Some(pin) => {
                            pins += 1;
                            Identity::Pinned(pin)
                        }
                        None => Identity::Unpinned,
                    }
                }
                Ok((_, crate::rooted_fs::Judged::File(_))) | Err(_) => Identity::Unpinned,
                // No regular file at the path: a destination that is
                // nothing else is left out.
                Ok(_) if candidate.only_destination() => continue,
                Ok(_) => Identity::Unpinned,
            };
            candidates.push(candidate);
        }
        Ok(RewritePreview {
            revision,
            log_revision: Arc::clone(&self.rename_log_revision),
            items,
            candidates,
        })
    }

    /// Whether a link rewrite's planning takes the Windows folder path,
    /// recording a file a folder item of the move holds in place of pinning
    /// it: on Windows, where a handle open inside a folder refuses the
    /// folder's rename, and in a test build where
    /// `rewrite_pin_hooks::windows_folder_path` selects it.
    fn folder_exception(&self) -> bool {
        #[cfg(any(test, feature = "test-hooks"))]
        if rewrite_pin_hooks::selected(self) {
            return true;
        }
        cfg!(windows)
    }

    /// The record of the regular file at `rel` for the Windows folder path
    /// (`file_identity::record`), bounded by [`RECOVERY_RECORD_LIMIT`], as a
    /// judged read is: a folder that cannot be opened, the root's error
    /// included, is a refusal.
    fn record_identity(
        &self,
        rel: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> crate::file_identity::Recorded {
        match self.open_folder_of(rel) {
            Some((folder, leaf)) => {
                crate::file_identity::record(&folder, &leaf, RECOVERY_RECORD_LIMIT, cancelled)
            }
            None => crate::file_identity::Recorded::Refused,
        }
    }

    /// The folder of `rel`, opened through the root handle once the root is
    /// checked, and its leaf, as [`judge_file`](Self::judge_file) resolves a
    /// path; `None` where the root, the path or the folder fails.
    fn open_folder_of(&self, rel: &str) -> Option<(cap_std::fs::Dir, std::ffi::OsString)> {
        self.fs.ensure_root_available().ok()?;
        let (dir, rel_path) = self.fs.resolve_io(rel).ok()?;
        let leaf = rel_path.file_name()?.to_owned();
        let folder = match rel_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            Some(parent) => dir.open_dir(parent).ok()?,
            None => dir.try_clone().ok()?,
        };
        Some((folder, leaf))
    }

    /// The files a link rewrite of `plan` visits ([`RewriteCandidates`]):
    /// those the graph knows to link to an old path the plan maps, or to its
    /// `.md` stem, each taken from the path the last index gave it to its
    /// current path through the plan's map; the files the plan's renames
    /// moved; and every path of `live` (current paths, which the graph may
    /// lack), spelled as the rename log spells paths, without a leading `./`
    /// or a trailing `/`. Only the paths of the notes the graph indexes
    /// (`.md`, `.txt`) are kept, each once, sorted.
    ///
    /// The graph is asked in batches of at most 500 keys, one statement and
    /// one reader checkout each, and `cancelled` is asked before each batch,
    /// a yes being [`ChanError::Cancelled`]. A graph that cannot be opened or
    /// read ends the asking at the first batch that fails (a reader checkout
    /// can wait 2 s), and the answer is not complete: it holds what the
    /// earlier batches found, the moved files and `live`. No file of the
    /// workspace is touched.
    pub fn rewrite_candidates(
        &self,
        plan: &RewritePlan,
        live: &[String],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<RewriteCandidates> {
        let mut keys: Vec<String> = plan.augmented.keys().cloned().collect();
        keys.sort();
        let mut paths = std::collections::BTreeSet::new();
        let mut complete = true;
        for batch in keys.chunks(REWRITE_KEYS_PER_QUERY) {
            if cancelled() {
                return Err(ChanError::Cancelled);
            }
            let edges = self
                .graph()
                .and_then(|graph| graph.edges_to(batch, &[crate::graph::EdgeKind::Link]));
            match edges {
                Ok(edges) => {
                    for edge in edges {
                        let current = plan.effective.get(&edge.src).cloned().unwrap_or(edge.src);
                        paths.insert(current);
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        "graph unreadable; rewrite candidates are incomplete"
                    );
                    complete = false;
                    break;
                }
            }
        }
        paths.extend(plan.moved.keys().cloned());
        paths.extend(live.iter().map(|path| canonical_posix(path)));
        paths.retain(|path| fs_ops::is_indexable_text(path));
        Ok(RewriteCandidates {
            paths: paths.into_iter().collect(),
            complete,
        })
    }

    /// Rewrite the links of one file, `path`, by `plan`
    /// ([`RewritePlan::rewrite`]), as it is on the disk now, through
    /// `judgment`, the caller's judgment of the file at `path`
    /// ([`judge_file`](Self::judge_file)), and answer what was done
    /// ([`RewriteStep`]). The name is never judged anew: the read and the
    /// publication are both bound to the file `judgment` judged, so a file
    /// put at the name after the judgment was taken is `Changed`, neither
    /// read nor written. In this order:
    ///
    /// - a path that is not a note the graph indexes is `NotIndexable`, with
    ///   nothing looked at and `judgment` let go unused;
    /// - its bytes are read through `judgment` as
    ///   [`judged_look`](Self::judged_look) reads them, at most
    ///   [`RECOVERY_RECORD_LIMIT`], the root checked first: a name that no
    ///   longer holds the judged file unwritten (another file, no entry, a
    ///   folder on the way gone or no longer a folder, or a folder, a symlink
    ///   or a special file at the name), or a file that changed while it was
    ///   read, is `Changed`; a file over the bound and any other failure (the
    ///   root's among them) `Failed`;
    /// - bytes that are not UTF-8 are `NotUtf8`;
    /// - a text the plan leaves as it is is `Unchanged`, with nothing written;
    /// - a stage is opened in the file's folder as
    ///   [`open_stage_in_existing`](Self::open_stage_in_existing) opens one,
    ///   no folder made, and fed nothing ([`feed_stage`](Self::feed_stage)):
    ///   a folder missing by then is `Missing`, any other refusal `Failed` (a
    ///   read-only file is `path is read-only: <path>`);
    /// - the new text is written into the stage's temporary and published
    ///   over the judged file as
    ///   [`publish_staged_text_judged`](Self::publish_staged_text_judged)
    ///   publishes one (its gates, a text over the write budget refused; the
    ///   file's mode and attributes kept, the temporary synced, the replace
    ///   made only while the root and the folder are still named and the path
    ///   still names the judged file, unwritten), except that the file's
    ///   folder is synced after and no directory above it. Success is
    ///   `Rewritten` with the file's stat; a publication that published
    ///   nothing is `Changed` for the write conflict and `Failed` for any
    ///   other error; one after which the name may hold the new text is
    ///   `Unconfirmed`.
    ///
    /// `path` is spelled as the rename log spells paths, as
    /// [`RenamePlan::from_path`] is: a path spelled otherwise is read as a
    /// file that did not move. No folder is made and no temporary is left,
    /// whatever the answer. It takes and checks no path lock, holds nothing
    /// once it returns and keeps nothing between calls: a file that is open
    /// elsewhere is written as any other, and keeping it still from its read
    /// to its replace is the caller's.
    ///
    /// It remembers no visit, and the two limits of
    /// [`RewritePlan::rewrite`] are its own. A file the recorded renames
    /// moved, visited again, has its rewritten text read as its text from
    /// before its rename: its relative links resolve from its old folder
    /// again, and it is given another, wrong text, or none where a link then
    /// leads out of the root. And a link that names a path the log maps
    /// onward is rewritten whoever holds that name now: the log cannot tell a
    /// link to the name's earlier holder from one to its present holder, on a
    /// first visit as on a second; the one-call rename shares this, and a
    /// reindex, which clears the log, ends it. So every candidate, moved or
    /// not, is visited once per recorded plan, which is the caller's to hold.
    pub fn rewrite_candidate(
        &self,
        plan: &RewritePlan,
        path: &str,
        judgment: crate::FileJudgment,
    ) -> RewriteStep {
        use crate::rooted_fs::JudgedRead;

        if !fs_ops::is_indexable_text(path) {
            return RewriteStep::NotIndexable;
        }
        let bytes = match self.fs.judged_read(path, &judgment) {
            Ok(JudgedRead::Live { bytes, .. }) => bytes,
            Ok(JudgedRead::Moved) => return RewriteStep::Changed,
            Err(error) => return RewriteStep::Failed(error),
        };
        let Ok(text) = String::from_utf8(bytes) else {
            return RewriteStep::NotUtf8;
        };
        let Some(rewritten) = plan.rewrite(path, &text) else {
            return RewriteStep::Unchanged;
        };
        let open = match self.fs.open_stage_in_existing(path, AtomicWriteKind::Text) {
            Ok(open) => open,
            Err(ChanError::NotFound(_)) => return RewriteStep::Missing,
            Err(error) => return RewriteStep::Failed(error),
        };
        // The publication writes the text into the temporary itself.
        let staged = match self.fs.feed_stage(open, |_| Ok(())) {
            Ok(staged) => staged,
            Err(error) => return RewriteStep::Failed(error),
        };
        match self.fs.publish_staged_text_judged_as(
            staged,
            judgment,
            &rewritten,
            fs_ops::Durability::Folder,
        ) {
            Ok(stat) => RewriteStep::Rewritten(stat),
            Err(WriteFailure {
                error: ChanError::WriteConflict { .. },
                published: Published::No,
            }) => RewriteStep::Changed,
            Err(WriteFailure {
                error,
                published: Published::No,
            }) => RewriteStep::Failed(error),
            Err(WriteFailure {
                error,
                published: Published::Unknown,
            }) => RewriteStep::Unconfirmed(error),
        }
    }

    /// Copy a regular file or a directory subtree from `from` to `to`,
    /// both workspace-rooted POSIX paths. Unlike `rename` this DUPLICATES:
    /// the source is left untouched and no inbound links are rewritten
    /// (a copy creates new files with their own future identity; the
    /// next reindex picks up whatever links the copies carry).
    ///
    /// Invariants matched to `rename`:
    ///   * Source must be a regular file or a directory; a symlink or
    ///     other special file is refused (`SpecialFile`). Inside a
    ///     subtree copy, any special-file descendant is refused too, so
    ///     a copy can never materialize a symlink/device under the
    ///     workspace.
    ///   * `.chan/`, `.git/`, `.hg/` are skipped inside a subtree copy
    ///     (the same control dirs the walk filter and rename never
    ///     touch); copying them would duplicate VCS / app metadata.
    ///   * Each file is written into a stage beside `to` through
    ///     `RootedFs::write_atomic_stream` and `fs_ops::stream_and_publish_in`
    ///     (a synced temporary renamed into place, then its folder synced)
    ///     and honors the editable-text UTF-8 gate; the finished copy then
    ///     takes the name `to` only while nothing has it.
    ///
    /// `to` must NOT already exist (the caller resolves a free name
    /// first via `resolve_free_name` for paste-collision handling).
    ///
    /// Returns the list of created destination paths (workspace-rooted
    /// POSIX), so the server can note them as self-writes and the UI /
    /// graph can react. Sorted for stable diffs.
    pub fn copy(&self, from: &str, to: &str) -> Result<CopyOutcome> {
        self.fs.copy(from, to)
    }

    /// What a staged copy of `from` will read ([`CopySource`]), by a look
    /// that reads no byte and follows no final link: a regular file with its
    /// identity and the marks a write moves (length, modification time,
    /// change time), or a folder by its identity. The answer holds no
    /// handle. A symlink or a special file is `SpecialFile`, as
    /// [`copy`](Self::copy) refuses it, and a missing source `NotFound`.
    pub fn copy_source(&self, from: &str) -> Result<CopySource> {
        self.fs.copy_source(from)
    }

    /// Open the folder `dir` names (`""` for the root) once, to stage copies
    /// into ([`CopyFolder`]): every copy [`stage_copy`](Self::stage_copy)
    /// stages through it shares its one handle, so a batch of copies into
    /// one folder holds one descriptor of it, closed when the `CopyFolder`
    /// and every staged copy made through it are gone. The root is checked
    /// first. The folder is resolved as [`copy`](Self::copy) resolves a
    /// destination's folder, a symlink inside the root to a directory
    /// followed; it must exist: a folder missing on the way, the folder
    /// itself included, is `NotFound` naming it (`not found: <folder>`),
    /// with nothing made, and anything else on the way that is not a folder
    /// is the error [`missing_folders`](Self::missing_folders) answers for
    /// it. On Windows the handle does not share delete, so the folder cannot
    /// be renamed or removed while it is held.
    pub fn copy_folder(&self, dir: &str) -> Result<CopyFolder> {
        self.fs.copy_folder(dir)
    }

    /// Copy what `source` recorded to `to`, a workspace-rooted path that
    /// must be free, in a private stage made in `folder`, and seal the
    /// stage, publishing nothing:
    /// [`publish_staged_copy`](Self::publish_staged_copy) does that later,
    /// on any thread.
    ///
    /// `folder` must be the folder that holds `to`'s name, else the copy is
    /// `PathEscape` before anything is read or made. The checks then come
    /// in [`copy`](Self::copy)'s order: a destination
    /// inside the source is `DestinationInsideSource`, and a source gone by
    /// then `NotFound`, as `copy` answers both; the source must still be
    /// what `source` recorded (a file the same and unwritten, read from the
    /// handle its bytes come through; a folder the same), else the copy
    /// changed; an entry at `to` is `PathAlreadyExists(to)`; a folder's
    /// tree is preflighted as `copy` preflights it (a symlink or special
    /// file in it is `SpecialFile`, a name that is not UTF-8 an `Io`
    /// error). The root is checked, and the stage is a hidden directory made
    /// through `folder`'s shared handle by one exclusive `mkdir`
    /// (`.<leaf>.chan-copy-<suffix>`, the name `copy` stages under); no
    /// folder is opened again, and nothing else is made outside the stage.
    /// A folder removed since [`copy_folder`](Self::copy_folder) opened it
    /// is what that `mkdir` answers: on Linux `NotFound`; on Windows the
    /// held handle refuses the removal.
    ///
    /// Bytes go as `copy` sends them, through the bounded reader into an
    /// atomic temporary inside the stage, under the transfer budget
    /// (`WriteTooLarge`) and the UTF-8 rule of an editable-text name
    /// (`NonUtf8EditableText` naming the final path). `cancelled` is asked
    /// before each file and with each chunk; a yes ends the copy as
    /// [`ChanError::Cancelled`]. Each source file's identity and marks are
    /// read from its open handle before its first byte and compared once
    /// its read ends, however it ends (a write that shortens the file ends
    /// the read early and is a change too); each staged file is read back
    /// whole and compared with the SHA-256 taken as it streamed, another
    /// being an `Io` error naming the file; every folder made in the stage
    /// is synced, an empty one too.
    /// The seal is the stage's manifest (every folder and file in it with
    /// its identity) and the source's as read (every file with the marks it
    /// was read at, every folder by its identity).
    ///
    /// A copy whose source changed is [`ChanError::WriteConflict`] with no
    /// time. Every failure removes the stage before it answers, a removal
    /// that fails folded into the error.
    pub fn stage_copy(
        &self,
        source: &CopySource,
        folder: &CopyFolder,
        to: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StagedCopy> {
        self.fs.stage_copy(source, folder, to, cancelled)
    }

    /// Publish a copy [`stage_copy`](Self::stage_copy) staged, without
    /// replacing anything, and answer the paths it created, as
    /// [`copy`](Self::copy) does. In this order: the root is checked; the
    /// folder the stage was made in must still be the folder the
    /// destination's path names, else the copy is
    /// [`ChanError::WriteConflict`] and nothing is published or made; the
    /// stage, read again, must equal its sealed manifest, and the source,
    /// read again, the manifest it was read with (a file added, removed,
    /// replaced or written under a copied folder counts), else the same
    /// write conflict; then the stage takes the destination's name by a
    /// rename that refuses an existing entry, a name taken meanwhile being
    /// kept and the copy `PathAlreadyExists`, and a file the fallback copy
    /// arm created and lost before it was proved the write conflict naming
    /// the time of what has the name now; then the folder that holds the
    /// name is synced, for a file and a tree alike, and the root checked
    /// again. No check reads a byte: each reads the stage's and the
    /// source's entries by their identity.
    ///
    /// Everything goes through the folder's shared handle the staged copy
    /// holds. A publication that fails has removed the stage, through that
    /// handle, before it answers; one that succeeds leaves nothing of the
    /// stage.
    pub fn publish_staged_copy(&self, staged: StagedCopy) -> Result<CopyOutcome> {
        self.fs.publish_staged_copy(staged)
    }

    /// Resolve a non-colliding destination path for pasting `name` into
    /// directory `dest_dir` (workspace-rooted POSIX). If `dest_dir/name` is
    /// free it is returned as-is; otherwise a Finder-style " copy" /
    /// " copy 2" suffix is inserted before the extension until a free
    /// name is found. Used by the server's paste handler so copy AND
    /// cut-into-a-name-collision both resolve to a fresh name rather
    /// than overwriting (we never silently clobber).
    ///
    /// The check is best-effort against the live tree. The copy or rename
    /// that then uses the name commits with a rename that refuses an
    /// existing destination, so a name another writer takes after this
    /// check is kept and the operation is `PathAlreadyExists`; the server's
    /// paste answers that as a conflict rather than retrying.
    pub fn resolve_free_name(&self, dest_dir: &str, name: &str) -> Result<String> {
        self.fs.resolve_free_name(dest_dir, name)
    }

    /// Like [`Self::resolve_free_name`], treating workspace-relative paths
    /// already assigned in the same batch as occupied regardless of case.
    pub fn resolve_free_name_excluding(
        &self,
        dest_dir: &str,
        name: &str,
        reserved: &HashSet<String>,
    ) -> Result<String> {
        self.fs
            .resolve_free_name_excluding(dest_dir, name, reserved)
    }

    /// Rename a file or directory and rewrite every inbound link
    /// affected by the move. Atomicity is per-file: the rename is one
    /// filesystem op, then each affected source is rewritten via a
    /// CAS write so concurrent edits surface as a recorded conflict
    /// rather than a silent overwrite. The rename itself stands even
    /// if some rewrites fail; the link-rewrite pass is idempotent and
    /// can be retried later.
    ///
    /// What gets rewritten:
    ///   * `[label](href)` and `![alt](src)` whose normalized target
    ///     (resolved against the source file's pre-rename directory)
    ///     matches an old path that moved.
    ///   * `[[target]]` and `[[target|label]]` wiki links.
    ///   * Sources that were themselves inside the renamed subtree:
    ///     their outgoing relative links may need re-relativization
    ///     even when the target itself did not move, because the
    ///     source's directory changed.
    ///
    /// What does NOT get rewritten:
    ///   * Reference-style links (`[label][ref]` + `[ref]: url`).
    ///   * Bare autolinks (`<https://...>`).
    ///   * Any link with no graph backlink to the moved target. The
    ///     graph is the index of "what points where" and is built by
    ///     `reindex`; a freshly-added link landed since the last
    ///     reindex will not be picked up here. The next reindex pass
    ///     restores accuracy.
    ///
    /// On a stale graph (a freshly-renamed file whose backlinks were
    /// indexed before this call) this method behaves correctly: the
    /// graph still records edges by pre-rename target paths, which is
    /// exactly the lookup key we want.
    pub fn rename_with_link_rewrite(&self, from: &str, to: &str) -> Result<RenameOutcome> {
        self.rename_with_link_rewrite_with(from, to, &crate::progress::NoProgress)
    }

    /// As [`Self::rename_with_link_rewrite`], requiring the destination
    /// class from [`Self::preflight_rename`] at the rename. A successful
    /// move to [`RenameDestination::Absent`] vacated the source name even
    /// if another writer recreated it during link rewriting.
    pub fn rename_with_link_rewrite_checked(
        &self,
        from: &str,
        to: &str,
        destination: RenameDestination,
    ) -> Result<RenameOutcome> {
        self.rename_with_link_rewrite_with_limit(
            from,
            to,
            &crate::progress::NoProgress,
            fs_ops::LIST_TREE_LIMIT,
            Some(destination),
        )
    }

    /// `rename_with_link_rewrite` plus a `ProgressCallback`. One
    /// `ProgressStage::RenameRewrite` event fires per source file
    /// the rewriter visits, with `current` / `total` counting
    /// progress through the sorted source list. The split lets a
    /// directory rename of a 5k-file tree show live status in the
    /// editor instead of looking frozen.
    pub fn rename_with_link_rewrite_with(
        &self,
        from: &str,
        to: &str,
        progress: &dyn crate::progress::ProgressCallback,
    ) -> Result<RenameOutcome> {
        self.rename_with_link_rewrite_with_limit(from, to, progress, fs_ops::LIST_TREE_LIMIT, None)
    }

    fn rename_with_link_rewrite_with_limit(
        &self,
        from: &str,
        to: &str,
        progress: &dyn crate::progress::ProgressCallback,
        limit: usize,
        expected: Option<RenameDestination>,
    ) -> Result<RenameOutcome> {
        use crate::progress::{ProgressEvent, ProgressStage};
        let destination = self.fs.preflight_rename_checked(from, to, expected)?;
        // Snapshot mapping BEFORE the rename so the file walker sees
        // the subtree in its old location. Empty mapping is fine
        // (e.g., directory rename with no descendants) and means the
        // rewrite pass is a no-op.
        let from_canon = canonical_posix(from);
        let to_canon = canonical_posix(to);
        let mapping = if from_canon == to_canon {
            HashMap::new()
        } else {
            self.snapshot_rename_mapping(&from_canon, &to_canon, limit)?
        };

        // Single rename op. From here on the on-disk tree reflects the
        // new layout; the graph is intentionally still stale (rebuilt
        // by the indexer later) and we use that staleness on purpose.
        if !self.fs.rename_checked(from, to, Some(destination))? {
            return Ok(RenameOutcome {
                renamed: vec![],
                rewritten: vec![],
                conflicts: vec![],
            });
        }

        if mapping.is_empty() {
            self.rename_log_append(&from_canon, &to_canon);
            return Ok(RenameOutcome {
                renamed: vec![(from_canon, to_canon)],
                rewritten: vec![],
                conflicts: vec![],
            });
        }

        // Effective mapping = prior rename log + this rename. The log
        // captures any moves since the last reindex; combining it with
        // this rename's pairs lets us:
        //   * Translate graph src columns (frozen at last reindex) to
        //     each source's current on-disk location, so a file moved
        //     in a prior rename still gets its outgoing links rewritten
        //     when a later rename touches one of its outgoing targets.
        //   * Translate stale link text whose target moved in a prior
        //     rename to the new current path, so a link that points to
        //     a path no longer on disk still rewrites correctly when
        //     it's brought back into scope by this rename.
        let mut effective: HashMap<String, String> = self.rename_log.lock().unwrap().clone();
        for (old, new) in &mapping {
            redirect(&mut effective, old, new);
        }
        // The plan adds the wiki stems to the effective mapping and keeps
        // the reverse view of this rename's mapping; each source's new text
        // is its `rewrite`.
        let plan = RewritePlan::new(effective, &mapping);

        // Collect source files that need a rewrite pass. Two sources of
        // candidates:
        //   1. Backlinks into the (cumulative) renamed set. The graph's
        //      src column is keyed by the path at last-index time; we
        //      translate it through `effective` to find the source's
        //      current on-disk location.
        //   2. Every file that moved in THIS rename. Its outgoing
        //      relative links may need re-relativization because the
        //      source's directory changed, even when the link target
        //      did not move.
        let mut sources_current: HashSet<String> = HashSet::new();
        if let Ok(graph) = self.graph() {
            for old in plan.augmented.keys() {
                if let Ok(edges) = graph.backlinks(old) {
                    for e in edges {
                        let current = plan.effective.get(&e.src).cloned().unwrap_or(e.src);
                        sources_current.insert(current);
                    }
                }
            }
        }
        for new in mapping.values() {
            sources_current.insert(new.clone());
        }

        let mut rewritten = Vec::new();
        let mut conflicts = Vec::new();
        let mut sources_sorted: Vec<String> = sources_current.into_iter().collect();
        sources_sorted.sort();
        let total_sources = sources_sorted.len() as u64;
        for (idx, src_current) in sources_sorted.into_iter().enumerate() {
            // Only rewrite markdown-class files (.md / .txt): images,
            // binaries, and arbitrary-text source files can be graph
            // nodes but never carry rewriteable markdown links.
            if !fs_ops::is_indexable_text(&src_current) {
                continue;
            }
            progress.on_progress(ProgressEvent {
                stage: ProgressStage::RenameRewrite,
                current: idx as u64,
                total: total_sources,
                label: Some(src_current.clone()),
                eta_secs: None,
            });
            let (content, stat) = match self.read_text_with_stat(&src_current) {
                Ok(pair) => pair,
                Err(_) => continue,
            };
            if let Some(new_md) = plan.rewrite(&src_current, &content) {
                match self.write_text_if_unchanged(&src_current, stat.mtime_ns, None, &new_md) {
                    Ok(()) => rewritten.push(src_current),
                    Err(_) => conflicts.push(src_current),
                }
            }
        }

        // Persist this rename's pairs to the cumulative log so the
        // next rename inside the same reindex window can see through
        // to current locations. The disk sidecar is updated in the
        // same critical section so a crash between the in-memory
        // mutation and the durable write would just drop the last
        // pair (`reindex` would rebuild the graph regardless).
        {
            let mut log = self.rename_log.lock().unwrap();
            for (old, new) in &mapping {
                redirect(&mut log, old, new);
            }
            if let Err(e) = persist_rename_log(&self.paths.graph_dir, &log) {
                tracing::warn!(
                    ?e,
                    "failed to persist rename_log after directory rename; \
                     cross-process chain will rely on reindex to recover",
                );
            }
            // A change of the log outside a record moves its revision by
            // two, under the mutex that holds the map.
            self.rename_log_revision.fetch_add(2, Ordering::AcqRel);
        }

        let mut renamed: Vec<(String, String)> = mapping.into_iter().collect();
        renamed.sort();
        Ok(RenameOutcome {
            renamed,
            rewritten,
            conflicts,
        })
    }

    /// Append a single pair to the cumulative rename log. Used for
    /// renames that don't go through the directory-snapshot path (e.g.
    /// a file `from` that doesn't exist on disk; rename still fired
    /// and chan-workspace can't know what was on the other side without
    /// re-reading the disk). It moves the log's revision by two, under
    /// the log's mutex, after the map changed and was persisted.
    fn rename_log_append(&self, old: &str, new: &str) {
        let mut log = self.rename_log.lock().unwrap();
        redirect(&mut log, old, new);
        // Persist before releasing the mutex so a concurrent reader
        // never sees a divergence between memory and disk. Failure
        // here is logged at warn but does not propagate: the rename
        // already succeeded on the filesystem, the link-rewrite
        // pass already used the (now-updated) in-memory map, and a
        // missed persist degrades to "next process loses cross-call
        // rename memory" -- recoverable via reindex.
        if let Err(e) = persist_rename_log(&self.paths.graph_dir, &log) {
            tracing::warn!(
                ?e,
                "failed to persist rename_log; cross-process chain will rely on reindex to recover",
            );
        }
        self.rename_log_revision.fetch_add(2, Ordering::AcqRel);
    }

    /// Pre-rename snapshot of every concrete file under `from`, paired
    /// with its post-rename path. A single file returns its own pair;
    /// directories return one entry per descendant file. The source
    /// subtree's listing budget is checked before anything moves.
    fn snapshot_rename_mapping(
        &self,
        from: &str,
        to: &str,
        limit: usize,
    ) -> Result<HashMap<String, String>> {
        let from_rel = self.rel(from)?;
        let meta = match self.fs.dir().symlink_metadata(&from_rel) {
            Ok(m) => m,
            Err(_) => return Ok(HashMap::new()),
        };
        if meta.is_file() {
            let mut m = HashMap::new();
            m.insert(from.to_string(), to.to_string());
            return Ok(m);
        }
        if !meta.is_dir() {
            return Ok(HashMap::new());
        }
        // The one-call rename has no cutoff: its walk runs to the end.
        Ok(self
            .walk_rename_tree(from, to, &from_rel, limit, &|| false)?
            .pairs)
    }

    /// The walk of the source folder `from`, at `from_rel`, of a rename to
    /// `to`: every regular file under it, keyed by its path as the walk
    /// spells it, paired with its path under `to`; how many entries the walk
    /// kept, the folder itself included; and how many it could not read
    /// ([`fs_ops::list_tree_prefix_counted`], bounded at `limit` and asking
    /// `cancelled` with each walked entry).
    fn walk_rename_tree(
        &self,
        from: &str,
        to: &str,
        from_rel: &std::path::Path,
        limit: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<RenameTree> {
        // Subtree entries stay workspace-relative, including source paths
        // reached through an in-root symlink component.
        let walked = fs_ops::list_tree_prefix_counted(
            self.root(),
            &self.root().join(from_rel),
            limit,
            cancelled,
        )?;
        let prefix = if from.is_empty() {
            String::new()
        } else {
            format!("{from}/")
        };
        let entries = walked.entries.len();
        let mut pairs = HashMap::new();
        for e in walked.entries {
            if e.is_dir {
                continue;
            }
            let suffix_opt = if prefix.is_empty() {
                Some(e.path.as_str())
            } else {
                e.path.strip_prefix(&prefix)
            };
            let Some(suffix) = suffix_opt else { continue };
            let new_path = if to.is_empty() {
                suffix.to_string()
            } else {
                format!("{to}/{suffix}")
            };
            pairs.insert(e.path, new_path);
        }
        Ok(RenameTree {
            pairs,
            entries,
            unread: walked.unread,
        })
    }

    // ---- search ----

    /// Run a search query against this workspace. Routes through the
    /// hybrid index facade; opens the index lazily on first call.
    /// Scope filtering is applied post-rank: the index doesn't
    /// track scope, so a buffered top-N is fetched and pruned to
    /// the requested limit after the prefix check.
    pub fn search(&self, query: &str, opts: &SearchOpts) -> Result<SearchResult> {
        let limit = if opts.limit == 0 { 50 } else { opts.limit } as usize;
        let fetch = if opts.scope.is_some() {
            limit * 4
        } else {
            limit
        };
        let mut res = self.index()?.search(query, opts.mode, fetch)?;
        if let Some(scope) = &opts.scope {
            res.hits.retain(|h| path_under(&h.path, scope));
        }
        res.hits.truncate(limit);
        Ok(res)
    }

    /// Re-index the whole workspace from scratch: walks the tree,
    /// parses every editable-text file, and rebuilds both the
    /// search index and the graph DB. Synchronous and blocking;
    /// the caller decides whether to spawn a worker. Returns the
    /// search-side build summary; graph-side errors short-circuit
    /// the rebuild.
    ///
    /// `cancel`: if set to true mid-build, the rebuild bails out
    /// with `ChanError::Cancelled`. The graph DB is cleared at the
    /// start so a cancelled rebuild leaves an empty graph (the next
    /// `index_stats()` reports `indexed_docs == 0`, which lets the
    /// server's auto-rebuild trigger re-fire on next boot). The BM25
    /// index is unaffected by cancellation: we never reach the
    /// commit, so tantivy discards every pending write.
    pub fn reindex(&self, cancel: Option<&AtomicBool>) -> Result<BuildSummary> {
        self.reindex_with(cancel, &crate::progress::NoProgress)
    }

    /// Same as `reindex`, but `progress` receives events from both
    /// passes: `ProgressStage::GraphRebuild` while the graph is
    /// being collected and `ProgressStage::IndexFile` /
    /// `ProgressStage::EmbedBatch` while the search index is being
    /// built. Consumers that don't care about progress pass
    /// `&NoProgress`; the no-arg `reindex` does that for them.
    /// A caller holding an `Arc<dyn ProgressCallback>` passes it
    /// deref-coerced to `&dyn ProgressCallback`.
    pub fn reindex_with(
        &self,
        cancel: Option<&AtomicBool>,
        progress: &dyn crate::progress::ProgressCallback,
    ) -> Result<BuildSummary> {
        self.reindex_with_aggression(cancel, progress, SearchAggression::Balanced)
    }

    /// Same as `reindex_with`, with an explicit search indexer
    /// resource profile for the search pass. The graph rebuild stays
    /// unchanged; the aggression level only affects search build
    /// workers, queue depth, embed batching, and server debounce.
    pub fn reindex_with_aggression(
        &self,
        cancel: Option<&AtomicBool>,
        progress: &dyn crate::progress::ProgressCallback,
        aggression: SearchAggression,
    ) -> Result<BuildSummary> {
        let recovery = self.recovery_execution(RecoveryAction::FullRebuild);
        let _serial = self.write_serial.lock().unwrap();
        // The rename log's revision before the graph walk, which the clear
        // below compares against.
        let log_revision = self.rename_log_revision.load(Ordering::Acquire);
        let policy = self.scope_policy();

        // Graph rebuild walks the tree once for headings + edges.
        // The search facade walks again for chunking + embeddings.
        // Two passes is the trade for a clean separation; per-file
        // I/O cost is trivial against the embedding work.
        //
        // The `rebuild.inprogress` marker spans both passes: it is
        // written before the graph rebuild starts and removed only
        // after the search index commits. A process killed at any
        // point in between leaves the marker on disk, which the
        // next `Workspace::open` promotes into a supervised full rebuild
        // instead of trusting an index that may have skipped its final commit.
        let marker_was_present = self.paths.graph_dir.join(REBUILD_MARKER).exists();
        self.write_rebuild_marker()?;
        if let Err(error) = self.rebuild_graph(cancel, progress, &policy) {
            // A listing over its cap refuses before either store is touched,
            // so the marker goes back to what it was: this pass's own marker
            // would only make the next open run the same refusal again, and
            // one an earlier pass left still means the stores may disagree.
            if matches!(error, ChanError::ListingTooLarge { .. }) && !marker_was_present {
                self.clear_rebuild_marker();
            }
            return Err(error);
        }
        #[cfg(any(test, feature = "test-hooks"))]
        rebuild_hooks::run(self, rebuild_hooks::Step::AfterGraph);
        let index = self.index()?;
        // Push the EFFECTIVE filter (global baseline unioned with this
        // workspace's `excluded_dirs` additions) to the index facade so the
        // walk under `build_all` agrees with the graph rebuild on which
        // subtrees to skip. Re-derived here, so a blocklist edit + reindex
        // re-walks against the new set without mutating the shared snapshot.
        index.set_scope_policy(policy);
        // Snapshot the vector epoch BEFORE reading the opt-in flag. A disable
        // flips the flag then bumps the epoch (clear_vectors), so sampling the
        // epoch first guarantees a build that read a stale `true` still observes
        // the bump via its in-build guards and drops the vectors, closing the
        // TOCTOU between the flag read and the build's epoch snapshot.
        // `unwrap_or(false)` fails safe: a dashboard read error yields a
        // BM25-only build, never an accidental embed. When opted in, bypass the
        // file cap so the whole tree embeds rather than falling back to
        // BM25-only above `EMBED_FILE_CAP`.
        let guard_epoch = index.vectors_epoch();
        let include_vectors = self.semantic_enabled().unwrap_or(false);
        let summary = index
            .build_all(
                BuildOptions {
                    include_vectors,
                    aggression,
                    ignore_embed_cap: include_vectors,
                    guard_epoch: Some(guard_epoch),
                },
                progress,
                cancel,
            )
            .map_err(|e| match e {
                crate::index::IndexError::Cancelled => ChanError::Cancelled,
                other => other.into(),
            })?;
        // Every rebuild caller passes here, and several drop the summary, so
        // the skipped files and the index's own failures are named in the log
        // on this thread, apart from each other. A file that vanished during
        // the walk is ordinary churn, not a warning.
        for (rel, error) in &summary.skipped {
            if error.kind() == std::io::ErrorKind::NotFound {
                tracing::debug!(path = %rel, %error, "reindex: source vanished during the read");
            } else {
                tracing::warn!(path = %rel, %error, "reindex: skipped unreadable source file");
            }
        }
        for (rel, error) in &summary.errors {
            tracing::warn!(path = %rel, %error, "reindex: failed to index file");
        }
        self.clear_rebuild_marker();
        // Sidecar drafts are excluded from BM25 and the content graph
        // until promotion. The main walk covers only the user root.
        // Drop the cumulative rename log only across a stable pass. The
        // rebuilt graph reflects every current path, so a translation the
        // log recorded before the walk began is a no-op (and would be
        // wrong if the user re-creates a file at a path we'd previously
        // redirected). A change of the log since the sample, or a
        // publication reserved at it (an odd sample), may be a rename the
        // rebuilt graph holds under its old name, whose redirect a later
        // plan still needs, so then the log and its sidecar are kept. The
        // compare-and-swap moves the revision by two from the sample only
        // where the sample is even and nothing moved it since, and is made
        // under the log's mutex, where every change of the map is made, so
        // no change comes between it and the clear. The in-memory map and
        // the persisted sidecar go in the same critical section so a
        // concurrent reader can't see an empty map while the file still
        // claims entries (or vice versa).
        {
            let mut log = self.rename_log.lock().unwrap();
            let moved = if log_revision.is_multiple_of(2) {
                self.rename_log_revision.compare_exchange(
                    log_revision,
                    log_revision + 2,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
            } else {
                Err(self.rename_log_revision.load(Ordering::Acquire))
            };
            match moved {
                Ok(_) => {
                    log.clear();
                    let path = self.paths.graph_dir.join(RENAME_LOG_FILE);
                    if let Err(e) = std::fs::remove_file(&path) {
                        if e.kind() != std::io::ErrorKind::NotFound {
                            tracing::warn!(
                                path = %path.display(),
                                ?e,
                                "failed to remove persisted rename_log after reindex",
                            );
                        }
                    }
                }
                Err(found) => tracing::debug!(
                    sample = log_revision,
                    found,
                    "reindex: rename log changed during the pass; kept with its sidecar",
                ),
            }
        }
        #[cfg(any(test, feature = "test-hooks"))]
        rebuild_hooks::run(self, rebuild_hooks::Step::AfterClear);
        recovery.complete()?;
        Ok(summary)
    }

    /// Execute one full-rebuild pass already claimed from the recovery
    /// coordinator. The caller owns the matching `finish_recovery` call.
    pub fn run_full_rebuild_pass(
        &self,
        pass: RecoveryPass,
        cancel: Option<&AtomicBool>,
        progress: &dyn crate::progress::ProgressCallback,
        aggression: SearchAggression,
    ) -> Result<BuildSummary> {
        if pass.action != RecoveryAction::FullRebuild || self.recovery_status().active != Some(pass)
        {
            return Err(ChanError::Io(format!(
                "full rebuild pass is not active: generation {}",
                pass.generation.get()
            )));
        }
        self.reindex_with_aggression(cancel, progress, aggression)
    }

    /// Stamp `paths.graph_dir/rebuild.inprogress`. Atomic write so a
    /// crash during marker creation never leaves a half-written file
    /// that would confuse the next open. The file body carries the
    /// unix timestamp so a stuck marker can be diagnosed against the
    /// workspace's modification history; we don't read the contents on
    /// open (existence is the signal).
    fn write_rebuild_marker(&self) -> Result<()> {
        std::fs::create_dir_all(&self.paths.graph_dir)?;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let body = format!("started_at = {ts}\n");
        fs_ops::atomic_write(&self.paths.graph_dir.join(REBUILD_MARKER), body.as_bytes())
    }

    /// Remove the marker. Best-effort: a stuck marker is harmless
    /// (next open just re-triggers the rebuild), so a remove failure
    /// here is logged but doesn't fail the reindex.
    fn clear_rebuild_marker(&self) {
        let path = self.paths.graph_dir.join(REBUILD_MARKER);
        if let Err(e) = std::fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "failed to clear rebuild.inprogress marker; \
                     next open will still re-trigger the rebuild",
                );
            }
        }
    }

    fn rebuild_graph(
        &self,
        cancel: Option<&AtomicBool>,
        progress: &dyn crate::progress::ProgressCallback,
        policy: &fs_ops::IndexScopePolicy,
    ) -> Result<()> {
        use crate::progress::{eta_secs_from, ProgressEvent, ProgressStage};
        #[cfg(test)]
        open_rebuild_probe(self, cancel);
        // Staged-and-swap: parse each file straight into sqlite
        // staging tables, then atomically swap them into the live
        // tables at the end. The staging rows are committed
        // per-file by the writer, so a mid-rebuild crash leaves a
        // durable parse cursor (MAX(rel_path) in staging_nodes).
        // The next reindex reads the cursor and resumes the walk
        // past it, skipping the redo of every already-staged file.
        // The swap is the only point where live tables are
        // mutated, so the previously-committed graph stays visible
        // to readers (autocomplete, backlinks) for the entire
        // duration of the rebuild and atomically flips to the new
        // shape at the end.
        let graph = self.graph()?;
        // Effective filter = global baseline + this workspace's blocklist
        // additions, so the graph rebuild skips the same subtrees the index
        // build does (both re-derive it per reindex). Only the files the
        // index reads are listed, and the cap counts those, so a tree of
        // directories and files the index never reads does not fail it.
        #[cfg(any(test, feature = "test-hooks"))]
        let limit = listing_limit_test_hooks::rebuild_listing_limit(self);
        #[cfg(not(any(test, feature = "test-hooks")))]
        let limit = fs_ops::LIST_TREE_LIMIT;
        let mut entries = fs_ops::list_indexable_files(self.root(), policy, limit, cancel)?;
        // In path order: a pass cut short has then staged every file up to
        // its cursor, the greatest staged path, which the resume skip below
        // relies on. A directory read hands its entries in no such order.
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        // Only Markdown files become graph documents. Plain text gets stat
        // rows for reconcile, replaced atomically with the staged graph.
        let total: u64 = entries
            .iter()
            .filter(|e| !e.is_dir && fs_ops::is_markdown_file(&e.path))
            .count() as u64;

        // Resume-or-fresh decision. A non-empty cursor means a
        // prior reindex crashed mid-parse and left staged rows;
        // those represent honest parse output for the files at or
        // below the cursor and should not be redone. We do
        // sanitize against the current disk file set so a file
        // that was staged but has since been deleted from disk
        // gets purged from staging before the swap.
        let initial_cursor: Option<String> = graph.staging_cursor()?;
        if initial_cursor.is_some() {
            tracing::info!(
                cursor = ?initial_cursor,
                "rebuild_graph: resuming from staged cursor",
            );
            let live: std::collections::HashMap<String, (Option<i64>, Option<i64>)> = entries
                .iter()
                .filter(|e| !e.is_dir && fs_ops::is_markdown_file(&e.path))
                .map(|e| (e.path.clone(), (e.mtime, Some(e.size as i64))))
                .collect();
            let purged = graph.sanitize_staging_against_live(&live, true)?;
            if purged > 0 {
                tracing::info!(
                    purged,
                    "rebuild_graph: removed staged rows stale against disk",
                );
            }
        } else {
            // Belt-and-braces clear in the fresh path: in
            // principle staging is already empty when cursor
            // is None, but a previous swap that committed live
            // but failed to clear staging would leave junk.
            // Cheap to run unconditionally on the no-resume
            // path.
            graph.clear_staging()?;
        }
        // Re-read the cursor AFTER sanitize so the skip below
        // uses the post-purge value. Sanitize can move the cursor
        // backwards (or to None) by deleting the tail of staged
        // rows, and using the pre-sanitize value would cause the
        // walk to skip past files that are no longer represented
        // in staging.
        let cursor: Option<String> = graph.staging_cursor()?;

        let mut seen: u64 = 0;
        let mut text_files = Vec::new();
        let started = std::time::Instant::now();
        for e in &entries {
            if let Some(c) = cancel {
                if c.load(Ordering::Relaxed) {
                    return Err(ChanError::Cancelled);
                }
            }
            if e.is_dir || !fs_ops::is_indexable_text(&e.path) {
                continue;
            }
            if !fs_ops::is_markdown_file(&e.path) {
                if self.read_text(&e.path).is_ok() {
                    text_files.push((e.path.clone(), e.mtime, Some(size_to_i64(e.size))));
                }
                continue;
            }
            // Resume skip: the listing is in path order, so a
            // less-or-equal comparison against the cursor matches
            // every file already staged in a prior session.
            if let Some(c) = cursor.as_deref() {
                if e.path.as_str() <= c {
                    seen += 1;
                    continue;
                }
            }
            progress.on_progress(ProgressEvent {
                stage: ProgressStage::GraphRebuild,
                current: seen,
                total,
                label: Some(e.path.clone()),
                eta_secs: eta_secs_from(started, seen, total),
            });
            seen += 1;
            #[cfg(test)]
            derived_state_read_probe(self, &e.path);
            let content = match self.read_text(&e.path) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let (title, node_kind, headings, edges, emails, aliases) =
                parse_for_graph(&e.path, &content);
            let fg = crate::graph::FileGraph {
                rel: e.path.as_str(),
                title: title.as_deref(),
                mtime: e.mtime,
                size: Some(size_to_i64(e.size)),
                node_kind,
                edges: &edges,
                headings: &headings,
                emails: emails.as_deref(),
                aliases: aliases.as_deref(),
            };
            graph.stage_file(&fg)?;
        }
        if let Some(c) = cancel {
            if c.load(Ordering::Relaxed) {
                return Err(ChanError::Cancelled);
            }
        }
        // Swap staging into the live tables in one atomic txn.
        // Past this commit the previous live state is gone and the
        // new one is visible to readers.
        graph.swap_staging_with_text_files(&text_files)?;
        Ok(())
    }

    /// How many BM25 chunks are currently in the search index.
    /// Lazily opens the index on first call.
    pub fn num_indexed(&self) -> Result<u64> {
        Ok(self.index()?.stats().indexed_docs)
    }

    /// Snapshot of the search index. Used by the server's status
    /// endpoint.
    pub fn index_stats(&self) -> Result<crate::index::IndexStats> {
        Ok(self.index()?.stats())
    }

    /// Sorted workspace-relative file paths currently known to the
    /// persisted full-text index.
    pub fn indexed_paths(&self) -> Result<Vec<String>> {
        Ok(self.index()?.known_paths()?)
    }

    /// In-memory revision of the committed full-text reader. Valid only
    /// within this open workspace, including across commits that leave the
    /// document count unchanged.
    pub fn index_reader_generation(&self) -> Result<u64> {
        Ok(self.index()?.reader_generation())
    }

    /// The same committed paths as [`Self::indexed_paths`] for membership
    /// tests, stopping during the term scan when the caller disconnects.
    pub fn indexed_path_set(&self, cancelled: impl Fn() -> bool) -> Result<HashSet<String>> {
        self.index()?
            .indexed_path_set(cancelled)
            .map_err(|error| match error {
                crate::index::IndexError::Cancelled => ChanError::Cancelled,
                other => other.into(),
            })
    }

    fn dashboard_lock(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        self.dashboard_serial
            .lock()
            .map_err(|_| ChanError::Io("dashboard config lock poisoned".into()))
    }

    /// Load one coherent dashboard snapshot. The config remains disk-backed,
    /// but snapshots share the same boundary as updates so a reader cannot
    /// observe an update between individual fields.
    pub fn dashboard_snapshot(&self) -> Result<DashboardConfig> {
        let _serial = self.dashboard_lock()?;
        dashboard::load(&self.paths.root)
    }

    /// Apply `mutate` to the dashboard config and persist it only when the
    /// closure reports a change (so the toggles stay idempotent -- re-setting
    /// the current value writes nothing). The lock covers load through durable
    /// publication, so concurrent disjoint changes compose instead of replacing
    /// fields from a stale snapshot.
    fn update_dashboard(
        &self,
        mutate: impl FnOnce(&mut DashboardConfig) -> bool,
    ) -> Result<DashboardConfig> {
        let _serial = self.dashboard_lock()?;
        let mut cfg = dashboard::load(&self.paths.root)?;
        if mutate(&mut cfg) {
            dashboard::save(&self.paths.root, &cfg)?;
        }
        Ok(cfg)
    }

    /// Read the per-workspace Hybrid-search preference.
    /// Mirrors `DashboardConfig::semantic_enabled`; default-false on a
    /// workspace that has never set it via the CLI / API.
    /// Query-path callers consult this when no explicit `Mode` is
    /// passed.
    pub fn semantic_enabled(&self) -> Result<bool> {
        Ok(self.dashboard_snapshot()?.semantic_enabled)
    }

    /// Flip the per-workspace Hybrid-search preference.
    /// Enabling just persists the flag (the server's indexer rebuilds the
    /// vectors); disabling is destructive: it bins the vector store so a later
    /// re-enable rebuilds from scratch, mirroring `set_reports_enabled` dropping
    /// `report.jsonl`. The `chan workspace index enable-semantic` /
    /// `disable-semantic` CLI and the `/api/index/semantic/{enable,disable}`
    /// endpoints both route here; the change persists to `<root>/dashboard.toml`
    /// so a `chan serve` restart honours it.
    pub fn set_semantic_enabled(&self, enabled: bool) -> Result<()> {
        self.update_dashboard(|cfg| replace_if_changed(&mut cfg.semantic_enabled, enabled))?;
        if !enabled {
            // Opting out bins the vectors so a later re-enable rebuilds from
            // scratch. Best-effort: BM25 is untouched, and a wipe error logs and
            // proceeds rather than failing the toggle. The vector epoch (see
            // `Index::clear_vectors`) stops an embed pass that races this wipe
            // from leaving orphan shards, so only an outright filesystem wipe
            // failure (rare, logged) can leave vectors on disk while disabled.
            if let Err(e) = self.clear_semantic_index() {
                tracing::warn!(
                    error = %e,
                    "set_semantic_enabled(false): failed to clear vector store"
                );
            }
        }
        Ok(())
    }

    /// Read the configured embedding model id from the
    /// per-workspace index config. Used by the resolver so the model
    /// name flows through the same source as `set_model`.
    pub fn semantic_model(&self) -> Result<String> {
        Ok(self.index()?.config().model)
    }

    /// Why the workspace's model stands in for one it named that chan does
    /// not offer, for Settings and the CLI; `None` when nothing was replaced.
    pub fn semantic_model_note(&self) -> Result<Option<String>> {
        Ok(self.index()?.config().model_note())
    }

    /// Persist the per-workspace embedding model.
    /// The index layer validates the curated model id, clears stale
    /// vector metadata, and preserves BM25.
    pub fn set_semantic_model(&self, model: &str) -> Result<()> {
        self.index()?.set_model(model.to_owned())?;
        Ok(())
    }

    /// Bin the semantic vector store, leaving BM25 intact. Delegates to
    /// `Index::clear_vectors`. Called by the semantic-search disable path so a
    /// re-enable rebuilds vectors from scratch.
    pub fn clear_semantic_index(&self) -> Result<()> {
        self.index()?.clear_vectors()?;
        Ok(())
    }

    /// Read the per-workspace chan-report opt-in flag.
    /// Mirrors `DashboardConfig::reports_enabled`; default-TRUE for a brand-new
    /// workspace (reports on by default), while an
    /// existing workspace keeps its persisted value. Consumers gate
    /// `Workspace::report()` initialization + the per-workspace
    /// language-graph layer on this flag.
    pub fn reports_enabled(&self) -> Result<bool> {
        Ok(self.dashboard_snapshot()?.reports_enabled)
    }

    /// Flip the per-workspace chan-report opt-in.
    /// Idempotent on re-set. Enabling triggers a lazy
    /// initialization the next time `Workspace::report()` is called
    /// (no eager scan here so a flip from CLI returns fast);
    /// disabling is destructive -- drops the persisted
    /// `report.jsonl` so re-enabling later triggers a fresh
    /// scan. Mirrors `set_semantic_enabled`'s shape.
    pub fn set_reports_enabled(&self, enabled: bool) -> Result<()> {
        let _toggle = self.report.toggles.lock().unwrap();
        self.update_dashboard(|cfg| replace_if_changed(&mut cfg.reports_enabled, enabled))?;
        self.report.set_enabled(enabled);
        if !enabled {
            // Drop the persisted JSONL so a re-enable later
            // starts from a fresh scan. Best-effort: a missing
            // file is the desired state; any other error logs +
            // proceeds (next flush would overwrite anyway).
            let jsonl = self.paths.report.clone();
            match std::fs::remove_file(&jsonl) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!(
                    error = %e,
                    path = %jsonl.display(),
                    "set_reports_enabled(false): failed to drop report jsonl"
                ),
            }
        }
        Ok(())
    }

    /// The global machine-wide directory blocklist baseline (the
    /// `Registry::index_excluded_dirs` snapshot this workspace opened with),
    /// read-only here. The per-workspace CRUD only edits the additions; this
    /// is surfaced so the UI can show the baseline it sits on top of.
    pub fn global_excluded_dirs(&self) -> Vec<String> {
        self.walk_filter.excluded_dir_names.clone()
    }

    /// This workspace's own blocklist ADDITIONS (the editable set), on top of
    /// the global baseline.
    pub fn excluded_dirs(&self) -> Result<Vec<String>> {
        Ok(self.index()?.config().excluded_dirs)
    }

    /// The effective blocklist applied to this workspace's index + graph walk:
    /// union(global baseline, per-workspace additions). What the reindex walk
    /// actually skips.
    pub fn effective_excluded_dirs(&self) -> Result<Vec<String>> {
        Ok(self.scope_policy().configured().excluded_dir_names.clone())
    }

    /// Replace this workspace's blocklist additions. Persists the set, swaps
    /// one new generated scope, requests reconciliation, and synchronously
    /// rescans a warm report. Async callers must offload this entire call,
    /// including its serialized config write. Names are stored as given;
    /// matching is
    /// case-insensitive basename-at-any-depth, so the caller normalizes
    /// (trim / drop blanks / reject path separators / lower-case + dedupe).
    pub fn set_excluded_dirs(&self, dirs: Vec<String>) -> Result<()> {
        let _serial = self.write_serial.lock().unwrap();
        if self.excluded_dirs()? == dirs {
            return Ok(());
        }
        self.index()?.set_excluded_dirs(dirs)?;
        let mut configured = self.walk_filter.excluded_dir_names.clone();
        configured.extend(self.index()?.config().excluded_dirs);
        let policy = {
            let mut current = self.scope_policy.write().unwrap();
            let generation = self.request_policy_recovery(RecoveryAction::Reconcile);
            let policy = Arc::new(fs_ops::IndexScopePolicy::new(
                self.root().to_path_buf(),
                generation,
                fs_ops::WalkFilter::new(configured),
            )?);
            *current = Arc::clone(&policy);
            policy
        };
        if let Some(report) = self.report.get() {
            report.replace_policy(self.root(), policy, None)?;
        }
        Ok(())
    }

    /// Rebuild the generated scope after a repository-ignore file changed.
    ///
    /// Runs from the watcher fan-out, long after the startup worker has gone,
    /// so the pass it parks converges only because `request_policy_recovery`
    /// announces it to the installed driver.
    fn refresh_repository_scope(&self) -> Result<()> {
        let mut current = self.scope_policy.write().unwrap();
        let configured = current.configured().clone();
        let generation = self.request_policy_recovery(RecoveryAction::Reconcile);
        *current = Arc::new(fs_ops::IndexScopePolicy::new(
            self.root().to_path_buf(),
            generation,
            configured,
        )?);
        Ok(())
    }

    /// Read the per-workspace screensaver-enabled flag.
    /// Default-false on workspaces that pre-date the field; SPA arms
    /// the overlay state machine when true.
    pub fn screensaver_enabled(&self) -> Result<bool> {
        Ok(self.dashboard_snapshot()?.screensaver_enabled)
    }

    /// Flip the per-workspace screensaver-enabled flag.
    /// Idempotent. No filesystem side effects (unlike
    /// `set_reports_enabled`'s jsonl drop) -- the overlay state
    /// lives entirely client-side; this just persists the toggle.
    pub fn set_screensaver_enabled(&self, enabled: bool) -> Result<()> {
        self.update_dashboard(|cfg| replace_if_changed(&mut cfg.screensaver_enabled, enabled))
            .map(|_| ())
    }

    /// Read the idle window (seconds) before the
    /// SPA arms the overlay. Default 300.
    pub fn screensaver_timeout_secs(&self) -> Result<u32> {
        Ok(self.dashboard_snapshot()?.screensaver_timeout_secs)
    }

    /// Persist the idle window. SPA enforces a
    /// minimum + maximum client-side; chan-workspace stores whatever
    /// value lands.
    pub fn set_screensaver_timeout_secs(&self, secs: u32) -> Result<()> {
        self.update_dashboard(|cfg| replace_if_changed(&mut cfg.screensaver_timeout_secs, secs))
            .map(|_| ())
    }

    /// Read the persisted visual theme. Default
    /// plain on workspaces that pre-date the field.
    pub fn screensaver_theme(&self) -> Result<ScreensaverTheme> {
        Ok(self.dashboard_snapshot()?.screensaver_theme)
    }

    /// Persist the visual theme.
    pub fn set_screensaver_theme(&self, theme: ScreensaverTheme) -> Result<()> {
        self.update_dashboard(|cfg| replace_if_changed(&mut cfg.screensaver_theme, theme))
            .map(|_| ())
    }

    /// Atomically apply the optional screensaver state fields and return the
    /// resulting dashboard snapshot. Callers validate values before entering
    /// this core persistence boundary.
    pub fn update_screensaver(
        &self,
        enabled: Option<bool>,
        timeout_secs: Option<u32>,
        theme: Option<ScreensaverTheme>,
    ) -> Result<DashboardConfig> {
        self.update_dashboard(|cfg| {
            let mut changed = false;
            if let Some(enabled) = enabled {
                changed |= cfg.screensaver_enabled != enabled;
                cfg.screensaver_enabled = enabled;
            }
            if let Some(timeout_secs) = timeout_secs {
                changed |= cfg.screensaver_timeout_secs != timeout_secs;
                cfg.screensaver_timeout_secs = timeout_secs;
            }
            if let Some(theme) = theme {
                changed |= cfg.screensaver_theme != theme;
                cfg.screensaver_theme = theme;
            }
            changed
        })
    }

    /// Read the persisted PIN hash. `None` means no
    /// PIN is set. The hash bytes themselves NEVER leave the
    /// server in plaintext -- the `/api/screensaver/state` endpoint
    /// reports `pin_set: bool` and the verify endpoint compares
    /// bytes server-side. This getter is for the chan-server route
    /// + tests only.
    pub fn screensaver_pin_hash(&self) -> Result<Option<Vec<u8>>> {
        Ok(self.dashboard_snapshot()?.screensaver_pin_hash)
    }

    /// Persist or clear the PIN hash. `Some(bytes)`
    /// stores them verbatim (SPA does PBKDF2 client-side);
    /// `None` clears the PIN.
    pub fn set_screensaver_pin_hash(&self, hash: Option<Vec<u8>>) -> Result<()> {
        self.update_dashboard(|cfg| replace_if_changed(&mut cfg.screensaver_pin_hash, hash))
            .map(|_| ())
    }

    /// BOOT entry-point. Consumers call this after
    /// `Workspace::open` to kick off the optional indexing layers
    /// (semantic + reports) per the persisted feature flags. The
    /// baseline BM25 + graph + watcher path runs regardless; this
    /// is purely the optional-layer activation. Idempotent -- a
    /// second call is a no-op when the layers are already
    /// initialized. Errors during one layer don't block the
    /// other.
    pub fn boot(&self) -> Result<()> {
        let reports_enabled = self
            .dashboard_snapshot()
            .map(|config| config.reports_enabled)
            .unwrap_or(false);
        if reports_enabled {
            // Lazy initialization: `report_state()` constructs
            // `ReportState`, runs the initial scan if no JSONL
            // is persisted, and primes the watcher fanout. A
            // subsequent `Workspace::report()` consumes the same
            // published state.
            if let Err(e) = self.report_state() {
                tracing::warn!(
                    error = %e,
                    "boot: report_state initialization failed"
                );
            }
        }
        // Semantic-search initialization is already lazy through
        // the index() accessor; no separate boot step needed
        // here. The flag is consulted at query time by
        // `Workspace::search` to decide whether to engage Hybrid
        // mode.
        Ok(())
    }

    /// Re-index a single file, returning source read failures as errors.
    /// Callers that can skip unreadable files use
    /// [`Self::index_file_or_source_error`] to distinguish those failures
    /// from derived-state failures.
    ///
    /// Journal-bracketed: the call records a `PendingOp::Index`
    /// entry for `rel` before touching either backend and removes
    /// it after both commit. A crash mid-call leaves the entry on
    /// disk; the next `Workspace::open` schedules replay and exposes
    /// `needs_replay_writes()` while it remains outstanding.
    pub fn index_file(&self, rel: &str) -> Result<()> {
        match self.index_file_or_source_error(rel)? {
            None => Ok(()),
            Some(error) => Err(error),
        }
    }

    /// Re-index one file, preserving source failures separately from
    /// failures of the graph, search index or pending-writes journal.
    ///
    /// `Ok(None)` applies the file or declines it by extension, scope or
    /// size. `Ok(Some(error))` means its source could not be read or decoded
    /// and journaled cleanup succeeded: text that is not Markdown and does
    /// not decode keeps a stat stamp with no content entry, and any other
    /// failed read forgets the file. `Err(error)` means derived-state
    /// maintenance failed, including cleanup after a failed source read. All
    /// mutations hold `write_serial`.
    pub fn index_file_or_source_error(&self, rel: &str) -> Result<Option<ChanError>> {
        // Watcher-driven indexing sees ordinary saves through this public
        // entry point. Decline oversized included text before taking the
        // workspace mutation lock so it cannot stall unrelated derived-state
        // work. The helper repeats the gate for lock-owning callers
        // and for growth between this stat and lock acquisition.
        if fs_ops::is_indexable_text(rel)
            && self.scope_policy().includes(rel, false)
            && self
                .stat(rel)
                .is_ok_and(|stat| !stat.is_dir && stat.size > TEXT_WRITE_LIMIT)
        {
            return Ok(None);
        }
        let _serial = self.write_serial.lock().unwrap();
        self.index_file_serial_or_source_error(rel)
    }

    /// Index under the mutation lock with the two failure kinds held apart.
    ///
    /// `Ok(None)` indexed the file, or declined it by extension,
    /// scope or size, which are not failures. `Ok(Some(error))` could
    /// not read the user's own file: it is not valid UTF-8, the
    /// process cannot open it, or it vanished under the caller's
    /// walk. `Err` is the graph, the search index or the journal
    /// failing, which skipping one file does not fix.
    ///
    /// A recovery pass needs that split. Aborting the pass on one
    /// unreadable note leaves every file after it in the walk
    /// unindexed and re-parks the pass, and the driver then re-walks
    /// the whole tree and fails again with no cooldown. A failed read
    /// also settles this file's journal entry: a non-Markdown text file
    /// whose bytes do not decode is recorded as seen at its stat, and
    /// any other failure degrades the entry to a forget, so a file that
    /// can never be read stops seeding a failing Replay pass on every
    /// open and a reconcile does not read it again on every pass.
    fn index_file_serial_or_source_error(&self, rel: &str) -> Result<Option<ChanError>> {
        if !fs_ops::is_indexable_text(rel) {
            return Ok(None);
        }
        if !self.scope_policy().includes(rel, false) {
            self.forget_file_serial(rel)?;
            return Ok(None);
        }
        let stat = self.stat(rel).ok();
        if stat
            .as_ref()
            .is_some_and(|stat| !stat.is_dir && stat.size > TEXT_WRITE_LIMIT)
        {
            return Ok(None);
        }
        self.journal_record(rel, PendingOp::Index)?;
        // Stat BEFORE read. If a concurrent writer lands between the
        // two calls, the graph then holds the older (mtime, size)
        // tuple alongside the newer content; reconcile compares the
        // stamped tuple against the live stat on its next pass and
        // catches the drift. The opposite order (read-then-stat)
        // would stamp the post-write (mtime, size) onto the pre-write
        // content, leaving graph.stat == disk.stat and the drift
        // invisible to reconcile.
        #[cfg(test)]
        index_file_between_stat_and_read_hook();
        #[cfg(test)]
        derived_state_read_probe(self, rel);
        let content = match self.read_text(rel) {
            Ok(content) => content,
            Err(error) => {
                // The journal entry says "index this rel", and that
                // can never succeed while the file reads back as
                // garbage or not at all. Text that does not decode is
                // recorded as seen, which is what keeps reconcile from
                // reading it again on every pass. Anything else
                // degrades to a forget so graph and index agree the
                // file is not indexed, and so the entry stops seeding
                // a Replay pass that dies here on every open.
                let recorded = !fs_ops::is_markdown_file(rel)
                    && self.record_undecodable_text_serial(rel, stat.as_ref())?;
                if !recorded {
                    self.forget_file_serial(rel)?;
                }
                return Ok(Some(error));
            }
        };
        let result = self.index_file_inner(rel, stat, &content);
        if result.is_ok() {
            self.journal_clear_one(rel)?;
        }
        result.map(|()| None)
    }

    /// Record a non-Markdown text file whose bytes do not decode as
    /// UTF-8: a stat row at `stat`, marked as putting nothing in the
    /// index, with any entry a decodable earlier version left in the
    /// index dropped and the journal entry cleared. Reconcile then
    /// treats the file as seen until it changes on disk. Returns false,
    /// having recorded nothing, when the bytes cannot be read or do
    /// decode: a file the process cannot open keeps the forget path,
    /// because a chmod that fixes it does not change its stat.
    ///
    /// `read_text` folds the decode failure into an untyped I/O error,
    /// so the bytes are read once more to tell the two apart. That
    /// costs one extra bounded read on the pass that records the file.
    fn record_undecodable_text_serial(&self, rel: &str, stat: Option<&FileStat>) -> Result<bool> {
        let decodes = match self.read(rel) {
            Ok(bytes) => std::str::from_utf8(&bytes).is_ok(),
            Err(_) => return Ok(false),
        };
        if decodes {
            return Ok(false);
        }
        let mtime = stat.and_then(|s| s.mtime);
        let size = stat.map(|s| size_to_i64(s.size));
        let graph = self.graph()?;
        graph.stamp_text_file(rel, mtime, size)?;
        graph.mark_no_index_entry(rel)?;
        self.index()?.forget(rel)?;
        self.journal_clear_one(rel)?;
        Ok(true)
    }

    fn index_file_inner(&self, rel: &str, stat: Option<FileStat>, content: &str) -> Result<()> {
        let mtime = stat.as_ref().and_then(|s| s.mtime);
        let size = stat.as_ref().map(|s| size_to_i64(s.size));
        // Graph first, then search index. The graph is what the
        // editor consults for backlinks and link-autocomplete on
        // every keystroke; a stale graph is the more user-visible
        // failure mode. The search index is queried explicitly and
        // a stale BM25 row gets corrected on the next save or
        // rebuild. If graph succeeds and index_one fails, the
        // resulting drift is "search slightly stale", which the
        // user is less likely to notice and can recover via the
        // server's auto-rebuild trigger. The opposite ordering
        // (search-then-graph) made backlinks the silent victim.
        // The journal entry covers either ordering: the replay
        // path re-runs both so an asymmetric crash converges.
        //
        // Graph is Markdown-only: only `.md` becomes a document node.
        // Plain text has a separate stat row for reconcile. Its outgoing
        // graph data is removed; other notes still own links pointing to it.
        if fs_ops::is_markdown_file(rel) {
            let (title, node_kind, headings, edges, emails, aliases) =
                parse_for_graph(rel, content);
            self.graph()?.replace_file(FileRecord {
                rel,
                title: title.as_deref(),
                mtime,
                size,
                node_kind,
                outgoing: &edges,
                headings: &headings,
                emails: emails.as_deref(),
                aliases: aliases.as_deref(),
            })?;
        } else {
            self.graph()?.stamp_text_file(rel, mtime, size)?;
        }
        #[cfg(test)]
        index_commit_pause_for_test(self);
        // Hand the already-read content to the index so the read goes through
        // the Workspace sandbox exactly once. Snapshot the vector epoch BEFORE
        // reading the opt-in so a disable that races this save is reconciled by
        // index_one's post-write check even if we read a stale `true`. Embed
        // only when opted in; fail-safe to no-embed on a dashboard read error.
        let index = self.index()?;
        let guard_epoch = index.vectors_epoch();
        let include_vectors = self.semantic_enabled().unwrap_or(false);
        let chunks = index.index_one(rel, content, include_vectors, guard_epoch)?;
        if chunks == 0 {
            // The graph row says "seen at this stat" and nothing more.
            // Without the mark, reconcile would read the file on every
            // pass to learn that the index holds nothing for it.
            self.graph()?.mark_no_index_entry(rel)?;
        }
        Ok(())
    }

    /// Link-autocomplete lookup. Pass-through to
    /// `GraphView::link_targets`. The editor's `[[` typeahead binds
    /// to this: an empty `q` returns recent files; a non-empty `q`
    /// returns ranked file + heading matches. See `GraphView::link_targets`
    /// for the ranking and case-folding rules.
    pub fn link_targets(&self, q: &str, limit: u32) -> Result<Vec<crate::graph::LinkTarget>> {
        self.graph()?.link_targets(q, limit)
    }

    /// Resolve a wiki-link target string to an existing workspace
    /// file. The graph stores link dst nodes verbatim from
    /// markdown (e.g. `[[recipes/pasta]]` -> `dst="recipes/pasta"`),
    /// so backlinks queries match the stored form. Consumers that
    /// want to navigate to or read the actual file (the editor's
    /// click-on-link, or an MCP `read_file` call given a wiki target)
    /// call this to find the real path.
    ///
    /// Algorithm:
    ///   1. Split off `#anchor` (everything after the first `#`).
    ///      An empty anchor (target ends in `#`) becomes None.
    ///   2. Try `path.md`, then `path.txt`, then the exact `path`
    ///      (rare case: a file with no extension that matches by
    ///      name). Return the first hit as a regular file.
    ///   3. None when no candidate exists.
    ///
    /// Anchor strings are passed through unchanged; chan-workspace
    /// doesn't validate them against the file's headings (callers
    /// can do that via `GraphView::headings_of`).
    pub fn resolve_link(&self, target: &str) -> Option<ResolvedLink> {
        if target.is_empty() {
            return None;
        }
        let (path, anchor) = match target.split_once('#') {
            Some((p, a)) if !a.is_empty() => (p, Some(a.to_string())),
            // Trailing `#` (empty anchor): strip it; path is the
            // prefix, anchor None.
            Some((p, _)) => (p, None),
            None => (target, None),
        };
        if path.is_empty() {
            return None;
        }
        for candidate in [
            format!("{path}.md"),
            format!("{path}.txt"),
            path.to_string(),
        ] {
            if self.exists(&candidate) {
                // Best-effort kind lookup against the graph. If the
                // graph isn't open yet, the row is missing (file
                // indexed after this resolve, or never indexed), or
                // the query fails for any reason, fall back to
                // `File` so the caller still gets a resolution.
                // Kind-aware rendering is a hint, not a contract.
                let kind = self
                    .graph()
                    .ok()
                    .and_then(|g| g.node_kind(&candidate).ok().flatten())
                    .unwrap_or_default();
                return Some(ResolvedLink {
                    path: candidate,
                    anchor,
                    kind,
                    is_dir: false,
                });
            }
        }
        // A link that points at a directory resolves to the folder
        // itself; the caller opens it in the file browser rather than the
        // editor. Kind is irrelevant here (directories are not graph
        // nodes), so it keeps its default.
        if self.is_dir(path) {
            return Some(ResolvedLink {
                path: path.to_string(),
                anchor,
                kind: crate::graph::NodeKind::default(),
                is_dir: true,
            });
        }
        None
    }

    /// Drop a single file from the search index and graph. Used
    /// when the watcher reports a deletion.
    ///
    /// Graph first, search second, mirroring `index_file`. If the
    /// graph delete succeeds and the search delete fails, queries
    /// surface a "ghost" search hit pointing at a missing file; the
    /// caller then asks `Workspace::read` and gets `NotFound`, which is
    /// recoverable. The reverse ordering (search-then-graph) would,
    /// on a failure or crash between the two steps, leave the
    /// forgotten file's own node and outgoing edges in the graph: the
    /// graph would still list the file and its links would still
    /// show as backlinks on the files it points to, with no search
    /// hit to show anything is wrong until the journal replays the
    /// forget. Inbound edges from other files are not part of this:
    /// the graph keeps them on a forget because they describe the
    /// bodies of the files that hold the links.
    pub fn forget_file(&self, rel: &str) -> Result<()> {
        let _serial = self.write_serial.lock().unwrap();
        self.forget_file_serial(rel)
    }

    /// Drop every graph and search entry at or below a directory path.
    ///
    /// Each file remains journal-bracketed so a crash between the graph and
    /// search commits is replayable on the next open. A listing failure returns
    /// `Err` before any forget begins; a mutation failure travels with the
    /// attempted paths, including the failing path, in the returned outcome.
    pub fn forget_subtree(&self, rel: &str) -> Result<ForgetSubtreeOutcome> {
        let _serial = self.write_serial.lock().unwrap();
        #[cfg(any(test, feature = "test-hooks"))]
        subtree_test_hooks::before_listing(self)?;
        let rel = rel.trim_end_matches('/');
        let mut paths = self.graph()?.files()?;
        paths.extend(self.index()?.known_paths()?);
        if !rel.is_empty() {
            let child_prefix = format!("{rel}/");
            paths.retain(|path| path == rel || path.starts_with(&child_prefix));
        }
        // The empty relative path is the workspace root. Keep every known
        // path so a watcher `Removed { path: \"\", is_dir: true }` clears the
        // entire graph + search catalog instead of matching nothing against
        // the otherwise-invalid child prefix "/".
        paths.sort();
        paths.dedup();
        let mut attempted = 0;
        let outcome = paths.iter().try_for_each(|path| {
            attempted += 1;
            self.forget_file_serial(path)
        });
        paths.truncate(attempted);
        Ok(ForgetSubtreeOutcome { paths, outcome })
    }

    fn forget_file_serial(&self, rel: &str) -> Result<()> {
        self.journal_record(rel, PendingOp::Forget)?;
        let result = self.forget_file_inner(rel);
        if result.is_ok() {
            self.journal_clear_one(rel)?;
        }
        result
    }

    fn forget_file_inner(&self, rel: &str) -> Result<()> {
        self.graph()?.forget_file(rel)?;
        self.index()?.forget(rel)?;
        Ok(())
    }

    /// True while the pending-writes journal still needs replay.
    /// Open schedules replay automatically; callers may also invoke
    /// `replay_pending_writes()` explicitly.
    pub fn needs_replay_writes(&self) -> bool {
        if !self.pending_writes.lock().unwrap().is_empty() {
            return true;
        }
        let status = self.recovery_status();
        status
            .active
            .into_iter()
            .chain(status.pending)
            .any(|pass| pass.action == RecoveryAction::Replay)
    }

    /// Snapshot of the currently-journaled `(rel, op)` pairs.
    /// Exposed mostly for UI ("N pending writes") and tests; the
    /// recovery itself runs through `replay_pending_writes`.
    pub fn pending_writes(&self) -> Vec<(String, &'static str)> {
        self.pending_writes
            .lock()
            .unwrap()
            .iter()
            .map(|(rel, op)| {
                (
                    rel.clone(),
                    match op {
                        PendingOp::Index => "index",
                        PendingOp::Forget => "forget",
                    },
                )
            })
            .collect()
    }

    /// Re-run every journaled per-file op so graph and index
    /// converge to the on-disk truth, then clear the journal.
    /// Idempotent: an empty journal is a no-op, and a partial
    /// replay (errors on some entries) leaves the unprocessed
    /// entries journaled for the next call.
    ///
    /// Per-entry policy:
    ///   - `Index`: if the file still exists on disk, re-run
    ///     `index_file` (re-reads and re-commits both backends).
    ///     If it no longer exists, degrade to `forget_file`,
    ///     since the original mutation's intent (index this rel)
    ///     no longer makes sense against a missing file.
    ///   - `Index` over a file that exists but cannot be read:
    ///     log at warn and carry on. A non-Markdown text file whose
    ///     bytes do not decode is recorded as seen at its stat with
    ///     nothing in the index; a Markdown file that does not decode
    ///     and a file that cannot be opened degrade to `forget_file`.
    ///     The intent cannot be honoured and never will be, so
    ///     failing the pass here would only re-park it and fail
    ///     again on the next open.
    ///   - `Forget`: re-run `forget_file`. Idempotent against
    ///     already-cleaned backends.
    ///
    /// A failure of the graph or the search index itself still
    /// aborts the pass; only the user's own files are skipped.
    ///
    /// Returns the number of entries successfully replayed. An entry
    /// resolved by the unreadable-file degradation is not counted.
    pub fn replay_pending_writes(&self) -> Result<usize> {
        let recovery = self.recovery_execution(RecoveryAction::Replay);
        let _serial = self.write_serial.lock().unwrap();
        let entries: Vec<(String, PendingOp)> = self
            .pending_writes
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        let mut replayed = 0usize;
        for (rel, op) in entries {
            // Each replay runs through the journal-bracketed
            // public API, so a crash mid-replay leaves the entry
            // journaled again (in fact, never removed) and the
            // next open will retry.
            match op {
                PendingOp::Index => {
                    if self.exists(&rel) {
                        if let Some(error) = self.index_file_serial_or_source_error(&rel)? {
                            // Resolved rather than replayed: the
                            // entry has been settled by recording
                            // undecodable non-Markdown text or by a
                            // forget, so a file that can never be read
                            // stops failing this pass on every open.
                            tracing::warn!(
                                rel = %rel,
                                ?error,
                                "replay: file could not be read; recorded if non-Markdown text that does not decode, otherwise forgotten",
                            );
                            continue;
                        }
                    } else {
                        self.forget_file_serial(&rel)?;
                    }
                }
                PendingOp::Forget => {
                    self.forget_file_serial(&rel)?;
                }
            }
            replayed += 1;
        }
        recovery.complete()?;
        Ok(replayed)
    }

    /// Diff live files against graph documents, text stamps and index entries.
    /// Emit journaled `index_file` / `forget_file` calls for changed or missing
    /// entries. Unchanged indexed files are skipped, making this cheaper than
    /// a full `reindex`; it converges to that end state when the diff is correct.
    ///
    /// Use cases:
    ///   - Cold open after edits while the process was down: the
    ///     watcher missed every event between the last shutdown and
    ///     this open, so graph + index are stale. Reconcile catches
    ///     up without paying for files that did not change.
    ///   - Watcher overflow (inotify `IN_Q_OVERFLOW`, FSEvents
    ///     coalesce-loss): the consumer cannot trust the event
    ///     stream and falls back to reconcile to converge.
    ///   - Post-recovery sanity pass: after `replay_pending_writes`
    ///     drains the journal, a reconcile picks up any files
    ///     touched outside the journaled set.
    ///
    /// Diff policy compares the `(mtime, size)` tuple stamped on the
    /// graph document or text stamp row against the live `stat()` snapshot:
    ///   - File on disk but not in graph -> `index_file`.
    ///   - File on disk + graph row with different mtime -> `index_file`.
    ///   - File on disk + graph row with same mtime but a different
    ///     non-null size -> `index_file`. Catches same-mtime rewrites
    ///     that mtime alone misses (rapid back-to-back saves on
    ///     coarse-mtime filesystems, or tools that explicitly preserve
    ///     mtime across content edits).
    ///   - Legacy rows (size = NULL, predating the v5 migration) fall
    ///     back to mtime-only; the first `index_file` after upgrade
    ///     backfills the size column.
    ///   - File on disk + matching `(mtime, size)` tuple -> skip, except
    ///     a file missing from the index whose row does not say the
    ///     index has nothing for it is read, Markdown or text, to check
    ///     whether the active chunker would emit entries within the
    ///     incremental size ceiling. If so, `index_file` repairs it; if
    ///     not, the row is marked and no later pass reads the file at
    ///     that stat. Empty, whitespace-only and frontmatter-only
    ///     content stays skipped.
    ///     A failed repair probe is left for a later pass.
    ///   - Graph document, text stamp or index-only path missed by the walk ->
    ///     `forget_file` only if current policy excludes it or capability-relative
    ///     metadata confirms NotFound. Other outcomes retain the derived data.
    ///   - File on disk that needs indexing but cannot be read -> logged at
    ///     warn and listed in `ReconcileReport::failed`. A non-Markdown text
    ///     file whose bytes do not decode is recorded as seen at its stat
    ///     with nothing in the index, so later passes count it unchanged
    ///     until it changes on disk. A Markdown file, or a file that cannot
    ///     be opened or was removed between the walk and the read, is
    ///     dropped from both backends and tried again on the next pass.
    ///     The pass carries on, the way `rebuild_graph` already does for
    ///     the same failures; a failure of the graph or the index itself
    ///     still aborts it.
    ///
    /// Each emitted op runs through the journal-bracketed public
    /// API, so a crash during reconcile leaves a recoverable
    /// pending-writes journal behind. Reconcile is not transactional
    /// across the file set; partial progress is fine.
    ///
    /// Residual false-negative window: a rewrite that leaves both
    /// mtime AND size unchanged still slips by. The next save or full
    /// reindex covers it; closing this gap would require content
    /// hashing, which is far more expensive than the (mtime, size)
    /// stat check.
    pub fn reconcile(&self) -> Result<ReconcileReport> {
        let recovery = self.recovery_execution(RecoveryAction::Reconcile);
        #[cfg(test)]
        self.observe_recovery("reconcile before write_serial".to_string());
        let _serial = self.write_serial.lock().unwrap();
        #[cfg(test)]
        self.observe_recovery("reconcile acquired write_serial".to_string());
        #[cfg(test)]
        open_recovery_probe(self);
        #[cfg(test)]
        let walk_skip = RECONCILE_WALK_SKIP.with(|skip| skip.borrow_mut().take());
        // Snapshot the graph's view of the world: per-file
        // (mtime, size) tuples. Graph stores mtime as Unix
        // seconds and size as bytes (None for either component
        // on legacy rows predating the v5 migration).
        let graph_snapshot: std::collections::HashMap<String, (Option<i64>, Option<i64>)> = self
            .graph()?
            .files_with_stat()?
            .into_iter()
            .map(|(rel, mtime, size)| (rel, (mtime, size)))
            .collect();
        let index = self.index()?;
        let indexed_paths: std::collections::HashSet<String> =
            index.known_paths()?.into_iter().collect();
        // Rows whose content puts nothing in the index at the stamped
        // stat: no chunks, or bytes that do not decode. The repair probe
        // below skips them, so a file the index legitimately lacks is
        // read once, not on every pass.
        let nothing_indexed: std::collections::HashSet<String> = self
            .graph()?
            .paths_without_index_entry()?
            .into_iter()
            .collect();
        let chunking = index.config().chunking;
        // Index-only paths include orphaned text entries without a stat row.
        let known_paths: std::collections::HashSet<String> = graph_snapshot
            .keys()
            .chain(indexed_paths.iter())
            .cloned()
            .collect();

        // Walk the workspace applying the same filter the reindex uses
        // (.git, .chan, plus the per-Library WalkFilter blocklist).
        // Only editable-text files participate; binaries / images
        // are not indexed by either backend and so do not need
        // reconciliation.
        let policy = self.scope_policy();
        let mut disk_files: std::collections::HashMap<String, (Option<i64>, Option<i64>)> =
            std::collections::HashMap::new();
        for (rel, entry) in fs_ops::indexable_rel_files(self.root(), self.root(), &policy) {
            #[cfg(test)]
            if walk_skip.as_deref() == Some(&rel) {
                continue;
            }
            let meta = entry.metadata().ok();
            let mtime = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
            let size = meta.as_ref().map(|m| size_to_i64(m.len()));
            disk_files.insert(rel, (mtime, size));
        }

        let mut upserted: Vec<String> = Vec::new();
        let mut forgotten: Vec<String> = Vec::new();
        let mut failed: Vec<String> = Vec::new();
        let mut unchanged = 0usize;

        // Pass 1: every file currently on disk. New or modified
        // entries trigger an index_file; the pending-writes journal
        // covers crash recovery for each per-file commit pair.
        for (rel, (disk_mtime, disk_size)) in &disk_files {
            let mut needs_index = match graph_snapshot.get(rel) {
                None => true,
                Some((graph_mtime, graph_size)) => {
                    // Tighter diff than mtime alone: a file rewritten
                    // to the same length AND same mtime still slips
                    // by, but a change in either component is caught.
                    // Legacy rows (size = None) treat the size check
                    // as a skip and rely on mtime; a single subsequent
                    // index_file backfills the size column.
                    graph_mtime != disk_mtime
                        || (graph_size.is_some() && disk_size.is_some() && graph_size != disk_size)
                }
            };
            if !needs_index
                && !indexed_paths.contains(rel)
                && !nothing_indexed.contains(rel)
                && disk_size.is_none_or(|size| (1..=size_to_i64(TEXT_WRITE_LIMIT)).contains(&size))
            {
                // A rebuild writes a file's row before the search build reads
                // it, and that read can fail, so a matching row with no index
                // entry is read once, whatever the file's kind: content with
                // chunks is indexed again, content without is marked so no
                // later pass reads it. Respect the incremental indexer's
                // existing size ceiling.
                #[cfg(test)]
                derived_state_read_probe(self, rel);
                match self.read_text(rel) {
                    Ok(content) => {
                        needs_index =
                            !crate::index::chunking::chunk(&content, &chunking).is_empty();
                        if !needs_index {
                            self.graph()?.mark_no_index_entry(rel)?;
                        }
                    }
                    Err(error) => {
                        tracing::debug!(
                            rel = %rel,
                            ?error,
                            "reconcile: could not probe text for a missing index entry; will retry",
                        );
                    }
                }
            }
            if needs_index {
                match self.index_file_serial_or_source_error(rel)? {
                    None => upserted.push(rel.clone()),
                    Some(error) => {
                        // Same policy `rebuild_graph` already applies
                        // to the same failures: one unreadable note
                        // must not strand every file after it in the
                        // walk, nor stop pass 2 from running at all.
                        tracing::warn!(
                            rel = %rel,
                            ?error,
                            "reconcile: file could not be read; recorded if non-Markdown text that does not decode, otherwise forgotten",
                        );
                        failed.push(rel.clone());
                    }
                }
            } else {
                unchanged += 1;
            }
        }

        // Pass 2 also reclaims index-only entries and files excluded by policy.
        let mut listed = ListedNames::new(self.fs.dir());
        for rel in &known_paths {
            if disk_files.contains_key(rel) {
                continue;
            }
            let should_forget = if !policy.includes(rel, false) {
                true
            } else {
                match self.fs.dir().symlink_metadata(rel) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
                    // On a case-insensitive volume the lookup also succeeds
                    // for a spelling a case-only rename replaced, of the file
                    // or of a directory above it; only the listings say which
                    // spellings are stored.
                    Ok(_) if listed.lists(rel) == Some(false) => {
                        tracing::debug!(
                            rel = %rel,
                            "reconcile: a listing no longer holds this spelling; forgetting it",
                        );
                        true
                    }
                    Ok(_) => {
                        tracing::debug!(
                            rel = %rel,
                            "reconcile: walk missed an existing path; keeping graph and index",
                        );
                        false
                    }
                    Err(error) => {
                        tracing::debug!(
                            rel = %rel,
                            ?error,
                            "reconcile: could not confirm missing path; keeping graph and index",
                        );
                        false
                    }
                }
            };
            if should_forget {
                self.forget_file_serial(rel)?;
                forgotten.push(rel.clone());
            }
        }

        upserted.sort();
        forgotten.sort();
        failed.sort();
        let report = ReconcileReport {
            upserted,
            forgotten,
            unchanged,
            failed,
        };
        recovery.complete()?;
        Ok(report)
    }

    /// Add an entry to the pending-writes journal and persist it.
    /// Must be called only while `write_serial` is held by the
    /// caller, so the on-disk shape stays in lockstep with the
    /// in-memory map.
    fn journal_record(&self, rel: &str, op: PendingOp) -> Result<()> {
        let snapshot = {
            let mut map = self.pending_writes.lock().unwrap();
            map.insert(rel.to_string(), op);
            map.clone()
        };
        #[cfg(any(test, feature = "test-hooks"))]
        journal_test_hooks::before_record(&self.paths.graph_dir, rel, op)?;
        persist_pending_writes(&self.paths.graph_dir, &snapshot)?;
        // The presence of any journaled entry implies "graph and
        // index may disagree about this rel until replay." A normal
        // in-process call does not request recovery because it clears
        // its own entry before returning. A crash leaves the durable
        // entry for the next open to seed into the coordinator.
        Ok(())
    }

    /// Remove a journaled entry and persist. Same locking
    /// preconditions as `journal_record`.
    fn journal_clear_one(&self, rel: &str) -> Result<()> {
        let snapshot = {
            let mut map = self.pending_writes.lock().unwrap();
            map.remove(rel);
            map.clone()
        };
        persist_pending_writes(&self.paths.graph_dir, &snapshot)?;
        Ok(())
    }

    #[cfg(feature = "embeddings")]
    pub(crate) fn models_dir(&self) -> &Path {
        &self.index_options.models_dir
    }

    fn index(&self) -> Result<&Index> {
        if let Some(idx) = self.index.get() {
            return Ok(idx);
        }
        let idx =
            Index::open_with_options(self.root(), &self.paths.index, self.index_options.clone())?;
        let _ = self.index.set(idx);
        Ok(self.index.get().unwrap())
    }

    // ---- graph ----

    /// View into the workspace's graph DB.
    pub fn graph(&self) -> Result<&GraphView> {
        if let Some(g) = self.graph.get() {
            return Ok(g);
        }
        let g = GraphView::open(&self.paths.graph_db)?;
        let _ = self.graph.set(g);
        Ok(self.graph.get().unwrap())
    }

    /// All contact-kind notes in the workspace, sorted by display name.
    /// Pass-through to `GraphView::contacts`. Convenience for callers
    /// (CLI, tests) that want the full list; the editor `@` picker
    /// and `GET /api/contacts` should call `contacts_filtered`
    /// instead so the case-insensitive contains filter and result cap
    /// run inside SQLite.
    pub fn contacts(&self) -> Result<Vec<crate::graph::ContactNode>> {
        self.graph()?.contacts()
    }

    /// Filtered contact-kind notes. `query` is matched case-
    /// insensitively against title, basename, and the joined email
    /// column inside SQLite, and `limit` caps the row count so
    /// picker keystrokes stay O(limit) regardless of how many
    /// contacts the workspace holds. `query` of `None` or empty returns
    /// up to `limit` contacts in display-name order.
    pub fn contacts_filtered(
        &self,
        query: Option<&str>,
        limit: usize,
    ) -> Result<Vec<crate::graph::ContactNode>> {
        self.graph()?.contacts_filtered(query, limit)
    }

    // ---- watch ----

    /// Start a recursive filesystem watcher on the workspace. Drop
    /// the returned `WatchHandle` to stop. Events for `.chan/`
    /// and `.git/` are filtered out.
    ///
    /// Registration does not trigger a scan. While a report builds, the
    /// watcher records changes to replay before publishing the index.
    pub fn watch(self: &Arc<Self>, cb: Arc<dyn WatchCallback>) -> Result<WatchHandle> {
        let report_fan: Arc<dyn WatchCallback> = ReportFanOut::new(
            cb,
            Arc::clone(&self.report),
            Arc::clone(&self.write_serial),
            Arc::clone(&self.persisted_report_refresh),
        );
        let fan: Arc<dyn WatchCallback> = Arc::new(ScopePolicyFanOut {
            workspace: Arc::downgrade(self),
            downstream: report_fan,
        });
        // Single recursive watcher for user content. Sidecar drafts are
        // edited through their own root and do not enter this watch feed.
        let roots = [crate::watch::WatchRoot::workspace(self.root())];
        // Same unified ignore set the bootstrap/index walk uses, so a
        // node_modules/target/venv/.git storm never reaches the
        // broadcast bus or the indexer.
        WatchHandle::start(&roots, Arc::clone(&self.scope_policy), fan)
    }

    // ---- report ----

    /// Count a single regular file without starting a workspace scan.
    /// Use the same policy, byte limit and language detector as a full report.
    pub fn file_report(&self, path: &str) -> Result<Option<crate::ReportFileStats>> {
        if !self.reports_enabled()? {
            return Ok(None);
        }
        let (dir, rel) = self.fs.resolve_io(path)?;
        let policy = self.scope_policy();
        if fs_ops::rel_path_text(&rel) != path || !policy.includes(path, false) {
            return Ok(None);
        }
        for part in rel.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            match dir.symlink_metadata(part) {
                Ok(m) if m.is_symlink() || (part == rel && !m.is_file()) => return Ok(None),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(ChanError::Report(e.to_string())),
            }
        }
        let file = match dir.open(&rel) {
            Ok(f) => f.into_std(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(ChanError::Report(e.to_string())),
        };
        let stats = chan_report::count_open_file(path, file)
            .map_err(|e| ChanError::Report(e.to_string()))?;
        Ok(stats.filter(|_| self.scope_policy().generation() == policy.generation()))
    }

    /// Whether a complete, compatible in-memory report can answer now.
    pub fn report_ready(&self) -> bool {
        self.report
            .get()
            .is_some_and(|r| r.policy_generation() == Some(self.scope_policy().generation().get()))
    }

    /// Files examined and files discovered by the active code report pass.
    pub fn report_progress(&self) -> (usize, usize) {
        self.report.progress()
    }

    /// Prepare the shared index without copying its file rows.
    pub fn prepare_report(&self, cancel: &AtomicBool) -> Result<()> {
        self.report_state_cancelable(Some(cancel)).map(drop)
    }

    /// One page of matching files from the shared code report.
    pub fn language_page(
        &self,
        language: &str,
        dir: &str,
        offset: usize,
        limit: usize,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<crate::ReportFileStats>> {
        Ok(self
            .report_state_cancelable(cancel)?
            .language_page(language, dir, offset, limit))
    }

    /// Return a complete in-memory snapshot without loading from disk.
    pub fn ready_report(&self) -> Option<Report> {
        let state = self.report.get()?;
        (state.policy_generation() == Some(self.scope_policy().generation().get()))
            .then(|| state.snapshot(&ReportScope::All))
    }

    /// Snapshot of the workspace's code/SLOC report covering every
    /// indexed file. Lazy on first call (full scan). Returned
    /// `Report` is a plain serde value; clone-and-shape is the
    /// caller's job.
    pub fn report(&self) -> Result<Report> {
        self.report_cancelable(None)
    }

    /// [`Workspace::report`] whose scan, cold or after a scope change, stops
    /// at the next walked entry or counted file once `cancel` is set,
    /// returning [`ChanError::Cancelled`]. A cancelled scan leaves the cached
    /// report as it was, so the next call scans again.
    pub fn report_cancelable(&self, cancel: Option<&AtomicBool>) -> Result<Report> {
        Ok(self
            .report_state_cancelable(cancel)?
            .snapshot(&ReportScope::All))
    }

    /// Return a maintained report snapshot without initializing a cold report.
    /// A warm report captured under an older scope generation is rescanned
    /// before it is returned.
    pub fn report_if_available(&self) -> Result<Option<Report>> {
        self.report_if_available_cancelable(None)
    }

    /// [`Workspace::report_if_available`] whose rescan stops as
    /// [`Workspace::report_cancelable`]'s scan does.
    pub(crate) fn report_if_available_cancelable(
        &self,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<Report>> {
        if self.report.get().is_some() {
            return Ok(Some(
                self.report_state_cancelable(cancel)?
                    .snapshot(&ReportScope::All),
            ));
        }
        if !self.reports_enabled()? {
            return Ok(None);
        }
        crate::report::load_snapshot_if_available(
            self.root(),
            &self.paths.report,
            self.scope_policy(),
        )
    }

    /// Snapshot of the report restricted to a workspace-relative
    /// POSIX prefix. Empty `prefix` is equivalent to `report()`.
    /// Missing files in the prefix produce empty roll-ups.
    pub fn report_for_prefix(&self, prefix: &str) -> Result<Report> {
        self.report_for_prefix_cancelable(prefix, None)
    }

    /// [`Workspace::report_for_prefix`] whose scan stops as
    /// [`Workspace::report_cancelable`]'s does.
    pub fn report_for_prefix_cancelable(
        &self,
        prefix: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Report> {
        Ok(self
            .report_state_cancelable(cancel)?
            .snapshot(&ReportScope::Prefix(prefix.to_string())))
    }

    /// Snapshot of the report restricted to an explicit list of
    /// workspace-relative paths. Paths absent from the index are
    /// silently ignored.
    pub fn report_for_files(&self, paths: &[String]) -> Result<Report> {
        self.report_for_files_cancelable(paths, None)
    }

    /// [`Workspace::report_for_files`] whose scan stops as
    /// [`Workspace::report_cancelable`]'s does.
    pub fn report_for_files_cancelable(
        &self,
        paths: &[String],
        cancel: Option<&AtomicBool>,
    ) -> Result<Report> {
        Ok(self
            .report_state_cancelable(cancel)?
            .snapshot(&ReportScope::Files(paths.to_vec())))
    }

    /// O(1) lookup of the maintained per-directory aggregation
    /// cache. `dir` is workspace-relative POSIX with no leading
    /// slash; trailing slashes are stripped. Empty string maps
    /// to the workspace root.
    ///
    /// Returns `Ok(None)` when no tracked file lives at or under
    /// the requested directory (so callers can serve a clean 404
    /// instead of an empty roll-up that looks indistinguishable
    /// from "real but empty"). The returned `Report` carries
    /// `totals`, `by_language`, and `cocomo` from the cache;
    /// `files` is left empty (dir queries do not enumerate
    /// per-file rows). Mirrors the shape `report_for_prefix`
    /// returns so chan-server can use the same response type for
    /// both endpoints.
    pub fn report_for_dir(&self, dir: &str) -> Result<Option<Report>> {
        Ok(self.report_state()?.dir_snapshot(dir))
    }

    /// Path to the persisted JSONL form of the report on disk.
    /// chan-workspace's writer thread keeps this file in sync with
    /// the in-memory index via debounced atomic writes.
    pub fn report_jsonl_path(&self) -> Result<std::path::PathBuf> {
        Ok(self.report_state()?.jsonl_path().to_path_buf())
    }

    fn report_state(&self) -> Result<Arc<ReportState>> {
        self.report_state_cancelable(None)
    }

    fn report_state_cancelable(&self, cancel: Option<&AtomicBool>) -> Result<Arc<ReportState>> {
        if !self.reports_enabled()? {
            return Err(ChanError::Report("Code reports are disabled".into()));
        }
        if let Some(s) = self.report.get() {
            self.refresh_report_scope_if_needed(&s, cancel)?;
            return Ok(s);
        }
        // The report's initial `Index::scan` walks the workspace and
        // reads every file (one descriptor at a time, but a full pass).
        // When it warms concurrently with a cold-boot search reindex it
        // adds to the descriptor pressure. Gate the scan start behind
        // the same reserve the reindex workers honor so the report walk
        // yields the table to editing + the terminal when fds are
        // tight. Cheap and best-effort: clear headroom returns at once.
        let _pacing_steps = crate::fd_budget::pace_reindex_worker(cancel);
        #[cfg(all(test, target_os = "linux"))]
        tests::record_report_pacing(self, _pacing_steps);
        let state = self.report.initialize(
            self.root(),
            &self.paths.report,
            || self.scope_policy(),
            cancel,
        )?;
        #[cfg(test)]
        tests::cancel_after_report_open(self, cancel);
        self.refresh_report_scope_if_needed(&state, cancel)?;
        Ok(state)
    }

    fn refresh_report_scope_if_needed(
        &self,
        report: &ReportState,
        cancel: Option<&AtomicBool>,
    ) -> Result<()> {
        let policy = self.scope_policy();
        if report.policy_generation() == Some(policy.generation().get()) {
            return Ok(());
        }
        let _serial = self.write_serial.lock().unwrap();
        let policy = self.scope_policy();
        if report.policy_generation() != Some(policy.generation().get()) {
            report.replace_policy(self.root(), policy, cancel)?;
        }
        Ok(())
    }

    fn rescan_persisted_report(&self) -> Result<()> {
        if !self.reports_enabled()? {
            return Ok(());
        }
        let report = self.report_state()?;
        let _serial = self.write_serial.lock().unwrap();
        report.replace_policy(self.root(), self.scope_policy(), None)
    }
}

impl DiskSide {
    /// Classify the path `rel` in `workspace` again by its metadata alone,
    /// for a reader whose classification found a directory there: nothing
    /// is opened and no byte is read, whatever has the path now. A regular
    /// file, a Windows reparse point excepted, is [`Reclassified::File`],
    /// whatever its name, size or bytes. Anything else is refused with the
    /// error the editable-text read
    /// ([`Workspace::read_text_with_stat`]) gives it, which that read
    /// reaches without reading a byte: `NotEditableText` at a name the
    /// extension classifier does not type as text, a directory included;
    /// otherwise a Windows reparse point first, as `SpecialFile` of kind
    /// `reparse point`, then `SpecialFile` of the kind its metadata names
    /// (`directory` for a directory) with the validated relative path,
    /// native separators. A look at the name that fails is refused with its
    /// error the same way. So the words of a refusal are that read's.
    pub fn reclassify(workspace: &Workspace, rel: &str) -> Reclassified {
        workspace.fs.reclassify_side(rel)
    }
}

/// Semantic text-write budget for a target with optional existing content.
///
/// New files use `TEXT_WRITE_LIMIT`. A legacy file already above that cap may
/// be rewritten up to its current size but may not grow.
pub fn semantic_write_budget(existing_file_size: Option<u64>) -> u64 {
    std::cmp::max(existing_file_size.unwrap_or(0), TEXT_WRITE_LIMIT)
}

/// `u64` byte counts (from `Metadata::len()` / `TreeEntry.size`)
/// projected into the `i64` column the graph uses for `size`.
/// Saturates instead of wrapping; a real-world file will never come
/// close to `i64::MAX` (9.22 EB), and a saturating value is still
/// usable for the reconcile `(mtime, size)` equality check.
fn size_to_i64(size: u64) -> i64 {
    i64::try_from(size).unwrap_or(i64::MAX)
}

#[cfg(test)]
#[derive(Default)]
struct ReportRefreshProbe {
    attempts: usize,
    fail_next: bool,
    panic_next: bool,
}

#[cfg(test)]
static REPORT_REFRESH_PROBES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, ReportRefreshProbe>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
fn arm_report_refresh_probe(root: std::path::PathBuf, fail_next: bool) {
    REPORT_REFRESH_PROBES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(
            root,
            ReportRefreshProbe {
                attempts: 0,
                fail_next,
                panic_next: false,
            },
        );
}

#[cfg(test)]
fn arm_report_refresh_panic_probe(root: std::path::PathBuf) {
    REPORT_REFRESH_PROBES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(
            root,
            ReportRefreshProbe {
                attempts: 0,
                fail_next: false,
                panic_next: true,
            },
        );
}

#[cfg(test)]
fn report_refresh_probe(workspace: &Workspace) -> Result<()> {
    let probes = REPORT_REFRESH_PROBES.get_or_init(Default::default);
    let (panic_next, fail_next) = {
        let mut probes = probes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(probe) = probes.get_mut(workspace.root()) else {
            return Ok(());
        };
        probe.attempts += 1;
        (
            std::mem::take(&mut probe.panic_next),
            std::mem::take(&mut probe.fail_next),
        )
    };
    if panic_next {
        panic!("injected persisted report refresh panic");
    }
    if fail_next {
        return Err(ChanError::Io(
            "injected persisted report refresh failure".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
fn take_report_refresh_attempts(root: &Path) -> usize {
    REPORT_REFRESH_PROBES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .remove(root)
        .map(|probe| probe.attempts)
        .unwrap_or(0)
}

#[cfg(test)]
struct OpenRecoveryProbe {
    root: std::path::PathBuf,
    tx: std::sync::mpsc::Sender<std::thread::ThreadId>,
}

#[cfg(test)]
static OPEN_RECOVERY_PROBE: std::sync::OnceLock<std::sync::Mutex<Option<OpenRecoveryProbe>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
fn open_recovery_probe(workspace: &Workspace) {
    let slot = OPEN_RECOVERY_PROBE.get_or_init(|| std::sync::Mutex::new(None));
    let mut probe = slot.lock().unwrap();
    if probe
        .as_ref()
        .is_some_and(|probe| probe.root == workspace.root())
    {
        if let Some(probe) = probe.take() {
            let _ = probe.tx.send(std::thread::current().id());
        }
    }
}

#[cfg(test)]
fn arm_open_recovery_probe(
    root: std::path::PathBuf,
    tx: std::sync::mpsc::Sender<std::thread::ThreadId>,
) {
    let slot = OPEN_RECOVERY_PROBE.get_or_init(|| std::sync::Mutex::new(None));
    *slot.lock().unwrap() = Some(OpenRecoveryProbe { root, tx });
}

/// Every file a workspace reads to feed the graph or the search index,
/// for the roots a test has armed. Both lanes record here: the per-file
/// `index_file` path that reconcile and replay drive, and the full graph
/// rebuild, which reads every Markdown file before the search build does.
/// A test can therefore tell a pass that skipped a file from one that read
/// it again, whichever lane ran.
#[cfg(test)]
static DERIVED_STATE_READS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, Vec<String>>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
fn derived_state_read_probe(workspace: &Workspace, rel: &str) {
    let slot = DERIVED_STATE_READS.get_or_init(Default::default);
    if let Some(reads) = slot.lock().unwrap().get_mut(workspace.root()) {
        reads.push(rel.to_string());
    }
}

#[cfg(test)]
pub(crate) fn arm_derived_state_read_probe(root: std::path::PathBuf) {
    let slot = DERIVED_STATE_READS.get_or_init(Default::default);
    slot.lock().unwrap().insert(root, Vec::new());
}

/// Disarm the probe for `root` and return what it recorded, sorted.
#[cfg(test)]
pub(crate) fn take_derived_state_reads(root: &Path) -> Vec<String> {
    let slot = DERIVED_STATE_READS.get_or_init(Default::default);
    let mut reads = slot.lock().unwrap().remove(root).unwrap_or_default();
    reads.sort();
    reads
}

#[cfg(test)]
struct OpenRebuildProbe {
    root: std::path::PathBuf,
    started: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static OPEN_REBUILD_PROBE: std::sync::OnceLock<std::sync::Mutex<Option<OpenRebuildProbe>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
fn open_rebuild_probe(workspace: &Workspace, cancel: Option<&AtomicBool>) {
    let slot = OPEN_REBUILD_PROBE.get_or_init(|| std::sync::Mutex::new(None));
    let probe = {
        let mut probe = slot.lock().unwrap();
        if probe
            .as_ref()
            .is_some_and(|probe| probe.root == workspace.root())
        {
            probe.take()
        } else {
            None
        }
    };
    let Some(probe) = probe else {
        return;
    };
    let _ = probe.started.send(());
    loop {
        if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
            return;
        }
        match probe
            .release
            .recv_timeout(std::time::Duration::from_millis(2))
        {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(test)]
fn arm_open_rebuild_probe(
    root: std::path::PathBuf,
    started: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
) {
    let slot = OPEN_REBUILD_PROBE.get_or_init(|| std::sync::Mutex::new(None));
    *slot.lock().unwrap() = Some(OpenRebuildProbe {
        root,
        started,
        release,
    });
}

// Test-only hook fired by `index_file_inner` between the `stat`
// and `read` syscalls so tests can deterministically simulate a
// concurrent writer landing in that window. The hook is a
// thread-local one-shot: `take()`'d on fire so a single
// `index_file` invocation triggers it at most once. In production
// builds the entire helper is `cfg(test)`-gated and there is no
// call site.
#[cfg(test)]
thread_local! {
    static INDEX_FILE_STAT_READ_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

// The next reconcile on this thread omits one path from its disk snapshot,
// simulating a walk error or a file beneath a filesystem boundary.
#[cfg(test)]
thread_local! {
    static RECONCILE_WALK_SKIP: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn index_file_between_stat_and_read_hook() {
    let hook = INDEX_FILE_STAT_READ_HOOK.with(|h| h.borrow_mut().take());
    if let Some(f) = hook {
        f();
    }
}

/// Arm the one-shot stat/read interleave hook for tests. The next
/// `index_file_inner` call on this thread fires `f` after the stat
/// and before the read, then clears the slot.
#[cfg(test)]
fn arm_index_file_stat_read_hook(f: Box<dyn FnOnce()>) {
    INDEX_FILE_STAT_READ_HOOK.with(|h| *h.borrow_mut() = Some(f));
}

/// Parse a file's content into the graph-side structures: the
/// title (for the graph node), the heading list (for graph
/// headings), the outgoing edges (links + tokens), and, for
/// contact-kind files, the joined email list and alias list
/// (both space-separated, lowercased). The search-side chunking is
/// done separately by the index facade.
//
// clippy's `type_complexity` lint fires because the return tuple is
// 6-wide. Folding into a struct would churn every call site in
// `rebuild_graph` + `index_file` for a style win; we keep the
// shape and silence the lint locally.
#[allow(clippy::type_complexity)]
fn parse_for_graph(
    rel: &str,
    raw: &str,
) -> (
    Option<String>,
    crate::graph::NodeKind,
    Vec<markdown::Heading>,
    Vec<crate::graph::Edge>,
    Option<String>,
    Option<String>,
) {
    let fm = markdown::parse_frontmatter(raw);
    let body_src = &raw[fm.body_offset..];
    let headings = markdown::parse_headings(body_src);
    let title = fm
        .data
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .or_else(|| {
            headings
                .iter()
                .find(|h| h.level == 1)
                .map(|h| h.text.clone())
        });
    // `chan.kind` lives under the chan namespace so user frontmatter
    // (which may already carry a `kind:` of its own for app-specific
    // reasons) cannot accidentally tip a regular note into a typed
    // surface. The registry is the extension point for future kinds.
    let node_kind = markdown::chan_kind(&fm.data)
        .map(|spec| spec.node_kind)
        .unwrap_or(crate::graph::NodeKind::File);
    let links = markdown::extract_links(body_src);
    let tokens = if fs_ops::is_markdown_file(rel) {
        markdown::extract_tokens(body_src)
    } else {
        Vec::new()
    };
    let edges = build_edges(rel, &links, &tokens);
    // Email extraction runs only for contact-kind files: a regular
    // note that mentions an email in passing should not get its
    // address mirrored into a `nodes.emails` column the picker can
    // surface, and skipping the scan for File-kind keeps the
    // hot-path cost zero on normal indexes.
    let emails = if matches!(node_kind, crate::graph::NodeKind::Contact) {
        let list = crate::contacts::extract_emails(body_src);
        if list.is_empty() {
            None
        } else {
            Some(list.join(" "))
        }
    } else {
        None
    };
    // Alias extraction: the `aliases:` top-level
    // frontmatter array names alternate strings that `@@<alias>`
    // mentions should resolve to this contact. Skip for File-kind
    // nodes (regular notes have no resolver semantics tied to the
    // word "aliases"); for contacts, lowercase + space-join so the
    // picker / mention resolver can run a single LIKE against the
    // column, mirroring the `emails` pattern.
    let aliases = if matches!(node_kind, crate::graph::NodeKind::Contact) {
        let list = fm
            .data
            .get("aliases")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if list.is_empty() {
            None
        } else {
            Some(list.join(" "))
        }
    } else {
        None
    };
    (title, node_kind, headings, edges, emails, aliases)
}

/// Whether `path` lies under the `prefix` directory. POSIX
/// separators on both sides; ASCII case-insensitive comparison.
///
/// Why case-insensitive: scope filters live in the search/UI layer
/// and reflect the user's mental model of directories, not the
/// filesystem's strict casing. APFS (default) and NTFS are
/// case-insensitive, so a scope of `"Notes"` matching a stored path
/// of `"notes/foo.md"` is what the user wants. ext4 is technically
/// case-sensitive, so the over-match here is theoretical: a user
/// would have to maintain `Notes/` and `notes/` as distinct directories
/// AND ask the search to scope into one without bleeding the other.
/// We accept that minor risk in exchange for predictable UX across
/// platforms. ASCII-only fold (no Unicode) matches the rest of the
/// crate's case-folding policy.
///
/// The trash's look for unfinished deletes under a folder
/// (`trash::unfinished_under`) matches folders by it too, so a folder
/// spelled in another case holds back what its own spelling would.
pub(crate) fn path_under(path: &str, prefix: &str) -> bool {
    let prefix = prefix.trim_end_matches('/');
    if prefix.is_empty() {
        return true;
    }
    if path.eq_ignore_ascii_case(prefix) {
        return true;
    }
    // Byte-level check sidesteps any UTF-8 boundary risk if a path
    // contains multibyte chars. We're comparing ASCII, so this is
    // safe and equivalent to the str form.
    let pb = prefix.as_bytes();
    let path_b = path.as_bytes();
    if path_b.len() < pb.len() + 1 {
        return false;
    }
    path_b[..pb.len()].eq_ignore_ascii_case(pb) && path_b[pb.len()] == b'/'
}

/// Transitive close: entries targeting `old` are redirected to `new` before
/// inserting the pair. `new` is used verbatim, even if it is already a key.
fn redirect(map: &mut HashMap<String, String>, old: &str, new: &str) {
    for v in map.values_mut() {
        if v == old {
            *v = new.to_string();
        }
    }
    map.insert(old.to_string(), new.to_string());
}

/// The map [`redirect`] leaves after redirecting each pair of `pairs`, in
/// order, into a copy of `log`, made in one pass: O(|log| + pairs), where
/// the pair-by-pair redirect walks the whole map for each pair. `cancelled`
/// is asked before each run of [`REDIRECT_PAIRS_PER_POLL`] pairs and before
/// each run of that many entries of `log`, a yes being
/// [`ChanError::Cancelled`].
///
/// A step `(old, new)` of `redirect` makes every value equal to `old` into
/// `new`, then sets `old` to `new`, overwriting what `old` held; the entry
/// it sets is not touched by its own step. So a value is mapped by each
/// later step whose `old` it equals, one step at a time: a chain follows
/// (`a -> b` then `b -> c` leaves `a -> c` and `b -> c`), a swap `(a, b),
/// (b, a)` leaves `a -> a` and `b -> a`, a key set twice keeps its last
/// pair's value as the steps after that pair map it, and a pair `(a, a)`
/// leaves `a -> a`.
///
/// The pairs are walked once from the last. `onward` maps a value to where
/// the steps after the one at hand take it (a value it lacks stays as it
/// is), so a step's key ends at its `new` taken through `onward`, and from
/// that step back a value equal to its `old` ends there too. The first
/// step the walk meets for a key is the key's last, whose value it keeps.
/// An entry of `log` whose key no step sets ends at its value taken through
/// `onward`, which by then holds every step.
fn redirected<'a>(
    log: &HashMap<String, String>,
    pairs: impl IntoIterator<Item = &'a (String, String)>,
    cancelled: &dyn Fn() -> bool,
) -> Result<HashMap<String, String>> {
    let pairs: Vec<&'a (String, String)> = pairs.into_iter().collect();
    let mut onward: HashMap<&str, &str> = HashMap::new();
    let mut inserted: HashMap<&str, &str> = HashMap::new();
    for (step, (old, new)) in pairs.into_iter().rev().enumerate() {
        if step % REDIRECT_PAIRS_PER_POLL == 0 && cancelled() {
            return Err(ChanError::Cancelled);
        }
        let fin = onward.get(new.as_str()).copied().unwrap_or(new.as_str());
        onward.insert(old.as_str(), fin);
        inserted.entry(old.as_str()).or_insert(fin);
    }
    let mut map = HashMap::with_capacity(log.len() + inserted.len());
    for (entry, (key, value)) in log.iter().enumerate() {
        if entry % REDIRECT_PAIRS_PER_POLL == 0 && cancelled() {
            return Err(ChanError::Cancelled);
        }
        if !inserted.contains_key(key.as_str()) {
            let value = onward
                .get(value.as_str())
                .copied()
                .unwrap_or(value.as_str());
            map.insert(key.clone(), value.to_string());
        }
    }
    map.extend(
        inserted
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string())),
    );
    Ok(map)
}

/// Read the persisted rename log from `graph_dir/rename_log.json`.
/// Best-effort: a missing file returns an empty map (fresh workspace,
/// or a clean reindex landed since the last process exit), and a
/// malformed file is logged and discarded rather than blocking
/// `Workspace::open`. The downside of "drop on parse error" is a one-
/// time loss of cross-process rename chain memory; the next reindex
/// rebuilds the graph from the live tree and the log becomes
/// irrelevant anyway.
fn load_rename_log(graph_dir: &std::path::Path) -> HashMap<String, String> {
    let path = graph_dir.join(RENAME_LOG_FILE);
    let raw = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return HashMap::new(),
        Err(e) => {
            tracing::warn!(path = %path.display(), ?e, "failed to read rename_log; starting empty");
            return HashMap::new();
        }
    };
    match serde_json::from_slice::<HashMap<String, String>>(&raw) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                ?e,
                "rename_log decode failed; starting empty (next reindex rebuilds anyway)",
            );
            HashMap::new()
        }
    }
}

/// Atomically persist the rename log so the on-disk copy never
/// observes a half-written body. We hold the in-memory mutex while
/// calling this (see `rename_log_append`), so the serialization
/// snapshot is consistent. Atomic-write is required: tearing under
/// power loss would leave a truncated JSON file that
/// `load_rename_log` would refuse and silently drop on next open.
fn persist_rename_log(graph_dir: &std::path::Path, log: &HashMap<String, String>) -> Result<()> {
    std::fs::create_dir_all(graph_dir)?;
    let body =
        serde_json::to_vec(log).map_err(|e| ChanError::Io(format!("rename_log encode: {e}")))?;
    fs_ops::atomic_write(&graph_dir.join(RENAME_LOG_FILE), &body)
}

/// Read the pending-writes journal from
/// `graph_dir/pending_writes.json`. Same best-effort semantics as
/// the rename log: missing file -> empty map; malformed -> warn +
/// empty map. A dropped journal under malformed-JSON is worse than
/// for the rename log (the consumer never replays the journaled
/// op), but the cost of refusing to open the workspace is higher; the
/// next per-file write or full reindex still converges. The next
/// per-file write or `reindex_with` repopulates a consistent
/// state.
fn load_pending_writes(graph_dir: &std::path::Path) -> HashMap<String, PendingOp> {
    let path = graph_dir.join(PENDING_WRITES_FILE);
    let raw = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return HashMap::new(),
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                ?e,
                "failed to read pending_writes; starting empty",
            );
            return HashMap::new();
        }
    };
    match serde_json::from_slice::<HashMap<String, PendingOp>>(&raw) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                ?e,
                "pending_writes decode failed; starting empty (any drift will surface at next save or full reindex)",
            );
            HashMap::new()
        }
    }
}

/// Atomically persist the pending-writes journal. Removes the file
/// entirely when the map is empty so the next `load_pending_writes`
/// short-circuits without a parse, and so an external eye on the
/// graph_dir sees "clean state" instead of "{}".
fn persist_pending_writes(
    graph_dir: &std::path::Path,
    map: &HashMap<String, PendingOp>,
) -> Result<()> {
    let path = graph_dir.join(PENDING_WRITES_FILE);
    if map.is_empty() {
        match std::fs::remove_file(&path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(ChanError::io_with_context(e, "remove pending_writes")),
        }
    }
    std::fs::create_dir_all(graph_dir)?;
    let body = serde_json::to_vec(map)
        .map_err(|e| ChanError::Io(format!("pending_writes encode: {e}")))?;
    fs_ops::atomic_write(&path, &body)
}

/// Parent directory of a workspace-rooted POSIX path. Returns the empty
/// string for files at the root (`"foo.md"` -> `""`). Used to seed
/// `normalize_href` so relative link resolution matches the rules in
/// `chan_workspace::markdown::links::normalize_href`.
fn parent_dir(rel: &str) -> String {
    match rel.rfind('/') {
        Some(i) => rel[..i].to_string(),
        None => String::new(),
    }
}

/// Compute a POSIX relative path from `source_dir` to `target`. Both
/// inputs are workspace-rooted (no leading slash). Walks up the source's
/// path until a common prefix with the target is reached, then
/// descends into the target. Returns `"."` if the two are equal.
fn relative_from(source_dir: &str, target: &str) -> String {
    let src_parts: Vec<&str> = if source_dir.is_empty() {
        Vec::new()
    } else {
        source_dir.split('/').collect()
    };
    let tgt_parts: Vec<&str> = if target.is_empty() {
        Vec::new()
    } else {
        target.split('/').collect()
    };
    let mut common = 0usize;
    while common < src_parts.len()
        && common < tgt_parts.len()
        && src_parts[common] == tgt_parts[common]
    {
        common += 1;
    }
    let ups = src_parts.len() - common;
    let mut out = String::new();
    for _ in 0..ups {
        out.push_str("../");
    }
    if common < tgt_parts.len() {
        out.push_str(&tgt_parts[common..].join("/"));
    }
    if out.is_empty() {
        ".".to_string()
    } else {
        out.trim_end_matches('/').to_string()
    }
}

/// Rewrite-callback wired to `Workspace::rename_with_link_rewrite`. Given
/// one link surfaced by the markdown scanner, returns `Some(new_href)`
/// to replace it. Resolves the link against the source's PRE-rename
/// directory (so a self-referential link inside a moved file still
/// resolves to the right target), maps the resolved target through
/// the rename, and reconstructs the href preserving its flavor
/// (workspace-rooted vs. `./` explicit vs. bare vs. `../`-rooted) and
/// the `?query` / `#anchor` suffix.
fn rewrite_href_for_move(
    link: markdown::links::LinkRef<'_>,
    src_old_dir: &str,
    src_new_dir: &str,
    mapping: &HashMap<String, String>,
) -> Option<String> {
    let href = link.href;
    // Split path vs ?query / #anchor.
    let (path_part, suffix) = split_path_suffix(href);
    if path_part.is_empty() {
        return None;
    }
    // Wiki convention (mirrors `build_edges`): a bare or `/`-prefixed
    // wiki target is workspace-rooted, NOT source-relative. Only `./` or
    // `../` prefixes flip it to source-relative. Standard markdown
    // hrefs follow ordinary relative-path semantics.
    let normalized_target = if matches!(link.kind, markdown::links::LinkRefKind::Wiki)
        && !path_part.starts_with("./")
        && !path_part.starts_with("../")
    {
        format!("/{}", path_part.trim_start_matches('/'))
    } else {
        path_part.to_string()
    };
    let resolved_old = markdown::links::normalize_href(&normalized_target, src_old_dir)?;
    let resolved_new = mapping
        .get(&resolved_old)
        .cloned()
        .unwrap_or_else(|| resolved_old.clone());
    // If the target didn't move AND the source didn't move, nothing
    // to do; bail before allocating the replacement string.
    if resolved_old == resolved_new && src_old_dir == src_new_dir {
        return None;
    }
    // Reconstruct the href as a relative path. Workspace-rooted forms
    // (markdown `/path` and wiki bare `[[name]]`) read as filesystem-
    // rooted to anything that isn't chan's own renderer (browsers,
    // GitHub, Obsidian on export), so every rewrite pass migrates
    // them to the round-trippable relative form. Wiki bare `[[name]]`
    // resolves to workspace root by chan's pre-existing convention, so
    // wiki rewrites MUST use an explicit `./` or `../` prefix to be
    // unambiguous as relative.
    let rel = relative_from(src_new_dir, &resolved_new);
    let new_path = match link.kind {
        markdown::links::LinkRefKind::Wiki => {
            if rel.starts_with("../") || rel == "." {
                rel
            } else {
                format!("./{rel}")
            }
        }
        markdown::links::LinkRefKind::Markdown => {
            // Same shape as wiki except the bare form is meaningful
            // for standard markdown links (it's a sibling-relative
            // path), so we only emit the `./` prefix when the original
            // had it OR when the original was workspace-rooted.
            let dot_explicit = path_part.starts_with('/') || path_part.starts_with("./");
            if dot_explicit && !rel.starts_with("../") && rel != "." {
                format!("./{rel}")
            } else {
                rel
            }
        }
    };
    let new_href = format!("{new_path}{suffix}");
    if new_href == href {
        None
    } else {
        Some(new_href)
    }
}

/// Split a link href into (path, suffix) where suffix is the first
/// `?query` / `#anchor` and everything after it. Either side may be
/// empty; whichever delimiter appears first wins.
fn split_path_suffix(href: &str) -> (&str, &str) {
    let q = href.find('?');
    let a = href.find('#');
    let cut = match (q, a) {
        (Some(qi), Some(ai)) => Some(qi.min(ai)),
        (Some(qi), None) => Some(qi),
        (None, Some(ai)) => Some(ai),
        (None, None) => None,
    };
    match cut {
        Some(i) => (&href[..i], &href[i..]),
        None => (href, ""),
    }
}

#[cfg(test)]
mod cap_err_tests {
    use crate::error::ChanError;
    use crate::fs_ops::map_cap_err;
    use std::io;
    use std::path::Path;

    #[test]
    fn missing_kind_survives_cap_error_mapping() {
        for message in [
            "The system cannot find the file specified. (os error 2)",
            "The system cannot find the path specified. (os error 3)",
        ] {
            let mapped = map_cap_err(
                io::Error::new(io::ErrorKind::NotFound, message),
                Path::new("notes/x.md"),
            );
            assert_eq!(mapped.to_string(), format!("io error: {message}"));
            assert!(
                matches!(mapped, ChanError::NotFound(_)),
                "kind lost: {mapped:?}"
            );
        }
    }

    /// Pin the cap-std error-string match. If cap-std ever rewords
    /// the message we use to detect a sandbox escape, this test
    /// fails and we fix the matcher in `map_cap_err`. Without this
    /// pin a silent regression would let "you tried to escape" land
    /// as a generic `Io` and break `ChanError::SymlinkEscape`
    /// callers.
    #[test]
    fn maps_cap_std_escape_message_to_symlink_escape() {
        let e = io::Error::other("a path led outside of the filesystem");
        let mapped = map_cap_err(e, Path::new("notes/x.md"));
        assert!(matches!(mapped, ChanError::SymlinkEscape(_)));
    }

    #[test]
    fn maps_other_io_errors_passthrough_to_io() {
        let e = io::Error::new(io::ErrorKind::PermissionDenied, "denied");
        let mapped = map_cap_err(e, Path::new("notes/x.md"));
        assert!(matches!(mapped, ChanError::Io(_)));
    }
}

#[cfg(test)]
mod path_under_tests {
    use super::path_under;

    #[test]
    fn matches_exact_and_descendant() {
        assert!(path_under("notes", "notes"));
        assert!(path_under("notes/a.md", "notes"));
        assert!(path_under("notes/sub/a.md", "notes"));
    }

    #[test]
    fn empty_prefix_matches_anything() {
        assert!(path_under("any/thing.md", ""));
        assert!(path_under("any/thing.md", "/"));
    }

    #[test]
    fn rejects_sibling_prefix_share() {
        // "notes-archive" must not match scope "notes".
        assert!(!path_under("notes-archive/a.md", "notes"));
    }

    #[test]
    fn case_insensitive_ascii() {
        assert!(path_under("Notes/a.md", "notes"));
        assert!(path_under("notes/a.md", "NOTES"));
        assert!(path_under("Notes/Sub/a.md", "notes/sub"));
    }

    #[test]
    fn trailing_slash_on_prefix_is_normalized() {
        assert!(path_under("notes/a.md", "notes/"));
        assert!(path_under("notes", "notes/"));
    }

    #[test]
    fn does_not_panic_on_multibyte_paths() {
        // Real-world: a directory named with non-ASCII. The byte-level
        // boundary check shouldn't trip.
        assert!(path_under("Café/a.md", "Café"));
        assert!(!path_under("Other/a.md", "Café"));
    }
}

/// Convert links + tokens into graph edges. Wiki links and
/// internal markdown links produce `Link` edges; tokens produce
/// `Tag` / `Mention` edges. External links (http://, mailto:) are
/// dropped because they don't connect to anything else in the
/// workspace's graph.
///
/// Markdown link hrefs (`[label](href)`) and image embeds
/// (`![alt](src)`) are run through `markdown::normalize_href` so
/// `/abs` and `../rel` write the same workspace-relative dst as the
/// equivalent bare path. Wiki-link targets (`[[name]]`) keep the
/// existing workspace-rooted-by-default convention; an explicit `./`
/// or `..` prefix opts into source-relative resolution.
fn build_edges(
    src: &str,
    links: &[markdown::Link],
    tokens: &[markdown::Token],
) -> Vec<crate::graph::Edge> {
    use crate::graph::{Edge, EdgeKind};
    let source_dir = match src.rfind('/') {
        Some(i) => &src[..i],
        None => "",
    };
    let mut out = Vec::new();
    for l in links {
        // Wiki-link convention: bare `[[name]]` and `[[a/b]]` are
        // workspace-rooted (the picker has always inserted them this
        // way). An explicit `./` / `..` prefix flips to source-
        // relative. Markdown links use standard relative semantics.
        let normalize_target = if l.wiki && !is_relative_marker(&l.target) {
            format!("/{}", l.target.trim_start_matches('/'))
        } else {
            l.target.clone()
        };
        let Some(dst) = markdown::normalize_href(&normalize_target, source_dir) else {
            continue;
        };
        // Anchors only mean something for markdown targets (heading
        // refs like `note.md#section`). For images/PDFs/etc. the `#`
        // suffix is an Obsidian-style param (`img.png#width=300`),
        // not a heading anchor, so drop it.
        let (_, anchor) = split_anchor(&l.target);
        let anchor = if dst.ends_with(".md") { anchor } else { None };
        out.push(Edge {
            src: src.to_string(),
            dst,
            kind: EdgeKind::Link,
            anchor,
        });
    }
    for t in tokens {
        match t {
            markdown::Token::Tag { name } => out.push(Edge {
                src: src.to_string(),
                dst: format!("#{name}"),
                kind: EdgeKind::Tag,
                anchor: None,
            }),
            markdown::Token::Mention { name } => out.push(Edge {
                src: src.to_string(),
                dst: format!("@@{name}"),
                kind: EdgeKind::Mention,
                anchor: None,
            }),
        }
    }
    out
}

/// True when a wiki-link target opts into source-relative resolution
/// via a leading `./` or `..` segment. Plain `[[name]]` and `[[a/b]]`
/// stay workspace-rooted (the picker's existing convention).
fn is_relative_marker(target: &str) -> bool {
    target == "." || target == ".." || target.starts_with("./") || target.starts_with("../")
}

/// Split a link target into (path, anchor). `path#section` becomes
/// `("path", Some("section"))`; a target without `#` returns
/// `(target, None)`.
fn split_anchor(target: &str) -> (String, Option<String>) {
    match target.split_once('#') {
        Some((p, a)) if !a.is_empty() => (p.to_string(), Some(a.to_string())),
        _ => (target.to_string(), None),
    }
}

/// Directory listings, each read once, for asking of many paths whether
/// every component is listed byte for byte by the directory above it (see
/// [`Workspace::parent_lists_name`]). A pass that checks paths under few
/// directories pays one `read_dir` per directory, not one per path.
struct ListedNames {
    dir: Arc<cap_std::fs::Dir>,
    /// Entry names by directory path, `""` for the root; `None` for a
    /// directory that could not be listed.
    parents: HashMap<String, Option<HashSet<std::ffi::OsString>>>,
    /// The key the test hooks count this value's listings under, set by a
    /// [`ListedFiles`] that owns it, which counts its own lstats under it.
    #[cfg(any(test, feature = "test-hooks"))]
    hooks_key: Option<std::path::PathBuf>,
}

impl ListedNames {
    fn new(dir: Arc<cap_std::fs::Dir>) -> Self {
        Self {
            dir,
            parents: HashMap::new(),
            #[cfg(any(test, feature = "test-hooks"))]
            hooks_key: None,
        }
    }

    /// Whether every component of `rel`, from the root down, is listed byte
    /// for byte by the directory above it, or `None` when a directory on the
    /// way cannot be listed. It stops at the first component its directory
    /// does not list, so it never lists a directory under a spelling the
    /// directory above does not hold; a path at the root reads the root
    /// alone.
    fn lists(&mut self, rel: &str) -> Option<bool> {
        let dir = &self.dir;
        #[cfg(any(test, feature = "test-hooks"))]
        let hooks_key = self.hooks_key.as_deref();
        let mut start = 0;
        loop {
            let end = rel[start..].find('/').map_or(rel.len(), |at| start + at);
            let parent = if start == 0 { "" } else { &rel[..start - 1] };
            let names = self
                .parents
                .entry(parent.to_owned())
                .or_insert_with(|| {
                    #[cfg(any(test, feature = "test-hooks"))]
                    if let Some(key) = hooks_key {
                        listing_limit_test_hooks::record_listed_file_listing(key, parent);
                    }
                    list_names(dir, parent)
                })
                .as_ref()?;
            if !names.contains(std::ffi::OsStr::new(&rel[start..end])) {
                return Some(false);
            }
            if end == rel.len() {
                return Some(true);
            }
            start = end + 1;
        }
    }
}

fn list_names(dir: &cap_std::fs::Dir, parent: &str) -> Option<HashSet<std::ffi::OsString>> {
    let entries = if parent.is_empty() {
        dir.entries()
    } else {
        dir.read_dir(parent)
    }
    .ok()?;
    entries
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<_>>()
        .ok()
}

/// The case-folding directory named by `CHAN_CASEFOLD_TEST_DIR`, for the
/// tests that need a case-insensitive volume, or `None` when it is unset.
/// The skip reason goes straight to stderr, past the test harness's output
/// capture, so a skipped run says so in the log instead of reading as a
/// pass. A directory that does not fold case fails the test.
#[cfg(test)]
pub(crate) fn casefold_test_dir(test: &str) -> Option<std::path::PathBuf> {
    use std::io::Write;
    let Some(dir) = std::env::var_os("CHAN_CASEFOLD_TEST_DIR") else {
        let _ = writeln!(
            std::io::stderr(),
            "{test}: skipped, CHAN_CASEFOLD_TEST_DIR names no case-folding directory"
        );
        return None;
    };
    let dir = std::path::PathBuf::from(dir);
    let probe = tempfile::TempDir::new_in(&dir).unwrap();
    std::fs::write(probe.path().join("Probe"), b"").unwrap();
    assert!(
        probe.path().join("probe").exists(),
        "CHAN_CASEFOLD_TEST_DIR={} does not fold case",
        dir.display()
    );
    Some(dir)
}

/// Rename `from` to `to` inside `dir` where the two differ only in case. A
/// Linux case-folding directory keeps the stored name on a direct rename
/// between two spellings of one name, so this goes through a temporary name
/// and leaves `to` stored, the state APFS reaches in one rename.
#[cfg(test)]
pub(crate) fn rename_case_only(dir: &Path, from: &str, to: &str) {
    let hop = dir.join("case-only-rename-hop");
    std::fs::rename(dir.join(from), &hop).unwrap();
    std::fs::rename(&hop, dir.join(to)).unwrap();
}

/// Wait until the file system holding `target` stamps a file written now
/// later than every time it stamped on `target`, so that a write to `target`
/// once this returns moves its modification and change times, however
/// coarse the clock the file system stamps files from. It writes a probe
/// beside `target` until the probe's modification time is later than both
/// `target`'s and the probe's own first: that first probe follows every
/// change to `target`, so a later one shows the clock has moved past them
/// all, the change time included, which the standard library does not read
/// on every platform. The probe is removed, and a clock that does not move
/// within five seconds fails the test.
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) fn wait_until_writes_are_stamped_after(target: &Path) {
    use std::time::{Duration, Instant};
    let leaf = target
        .file_name()
        .expect("the target names a file")
        .to_string_lossy();
    let probe = target.with_file_name(format!(".{leaf}.clock-probe"));
    let modified = |path: &Path| {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .unwrap_or_else(|error| panic!("the modification time of {}: {error}", path.display()))
    };
    let stamped = || {
        std::fs::write(&probe, b"probe").expect("write the clock probe");
        modified(&probe)
    };
    let since = modified(target).max(stamped());
    let bound = Instant::now() + Duration::from_secs(5);
    let moved = loop {
        if stamped() > since {
            break true;
        }
        if Instant::now() >= bound {
            break false;
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    std::fs::remove_file(&probe).expect("remove the clock probe");
    assert!(
        moved,
        "the clock of the file system holding {} did not move past {since:?} within 5 s, so a \
         write to it would not move its times",
        target.display()
    );
}

#[cfg(test)]
#[path = "workspace_rebuild_skip_tests.rs"]
mod rebuild_skip_tests;

#[cfg(test)]
#[path = "workspace_listing_cap_tests.rs"]
mod listing_cap_tests;

#[cfg(test)]
#[path = "workspace_promotion_tests.rs"]
mod promotion_tests;

#[cfg(test)]
#[path = "workspace_removal_tests.rs"]
mod removal_tests;

#[cfg(test)]
#[path = "workspace_removal_regression_tests.rs"]
mod removal_regression_tests;

#[cfg(test)]
#[path = "draft_lifecycle_regression_tests.rs"]
mod draft_lifecycle_regression_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Library;
    use crate::rooted_fs::split_name_ext;
    use tempfile::TempDir;

    fn fixture() -> (TempDir, TempDir, Arc<Workspace>) {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        (cfg, workspace_dir, workspace)
    }

    /// A folder being moved to the trash, under the trash's hidden name with
    /// a file in it, and a file under that name are absent from the
    /// workspace listing and from a copy of the folder holding them, whose
    /// preflight does not read them as sources (on Unix, a link inside the
    /// hidden folder is not refused); names beside the prefix are listed
    /// and copied.
    #[test]
    fn the_trash_hidden_name_is_left_out_of_listing_and_copy() {
        let (_cfg, root, workspace) = fixture();
        let root = root.path();
        std::fs::create_dir_all(root.join("notes/.chan-trash-del-1")).unwrap();
        std::fs::write(root.join("notes/.chan-trash-del-1/inner.md"), "moving").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("inner.md", root.join("notes/.chan-trash-del-1/link.md"))
            .unwrap();
        std::fs::write(root.join("notes/.chan-trash-del-2"), "moving").unwrap();
        std::fs::write(root.join("notes/.chan-trash-delx"), "user").unwrap();
        std::fs::write(root.join("notes/chan-trash-del-1"), "user").unwrap();
        std::fs::write(root.join(".chan-trash-del-3"), "moving").unwrap();

        let mut listed: Vec<String> = workspace
            .list("notes")
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        listed.sort();
        assert_eq!(listed, [".chan-trash-delx", "chan-trash-del-1"]);
        assert!(
            !workspace
                .list("")
                .unwrap()
                .iter()
                .any(|entry| entry.name.starts_with(".chan-trash-del-")),
            "the root listing shows the hidden name"
        );

        let copied = workspace.copy("notes", "copied").unwrap();

        let mut created = copied.created;
        created.sort();
        assert_eq!(
            created,
            ["copied/.chan-trash-delx", "copied/chan-trash-del-1"]
        );
        let mut on_disk: Vec<String> = std::fs::read_dir(root.join("copied"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        on_disk.sort();
        assert_eq!(on_disk, [".chan-trash-delx", "chan-trash-del-1"]);
        assert_eq!(
            std::fs::read_to_string(root.join("notes/.chan-trash-del-1/inner.md")).unwrap(),
            "moving"
        );
    }

    /// The editor's recovery store proves its root up to the chan home when
    /// it opens: the workspace's sidecar directory, `workspaces` and the
    /// chan home are synced, nearest first, and the store's own directory
    /// is not.
    #[cfg(unix)]
    #[test]
    fn editor_sessions_syncs_each_directory_up_to_the_chan_home() {
        use crate::fs_ops::durability_hooks::{self, Op};
        use std::sync::Mutex;
        let (home, _workspace_dir, workspace) = fixture();
        let sidecar = workspace.paths().root.clone();
        assert_eq!(
            sidecar.parent(),
            Some(home.path().join("workspaces").as_path())
        );
        let named = vec![
            ("store", workspace.paths().editor_sessions.clone()),
            ("sidecar", sidecar),
            ("workspaces", home.path().join("workspaces")),
            ("home", home.path().to_path_buf()),
        ];
        let synced = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&synced);
        let _observing = durability_hooks::observe(move |op| {
            if let Op::SyncDir(node) = op {
                for (name, path) in &named {
                    if durability_hooks::node(path).is_ok_and(|at| at == *node) {
                        log.lock().unwrap().push(*name);
                    }
                }
            }
            Ok(())
        });
        workspace.editor_sessions().unwrap();
        assert_eq!(
            *synced.lock().unwrap(),
            vec!["sidecar", "workspaces", "home"]
        );
    }

    /// A workspace whose effective transfer ceiling is `cap`, so a boundary
    /// test can cross it without writing gigabytes. The ceiling is
    /// configuration now, which is exactly what makes this possible.
    pub(super) fn fixture_with_transfer_cap(cap: u64) -> (TempDir, TempDir, Arc<Workspace>) {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let config_path = cfg.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("workspaces = []\n[transfer]\nmax_bytes = {cap}\n"),
        )
        .unwrap();
        let lib = Library::open_at(config_path).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        (cfg, workspace_dir, workspace)
    }

    fn await_recovery_ready(workspace: &Workspace) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !workspace.recovery_status().is_ready() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            workspace.recovery_status().is_ready(),
            "background startup recovery did not converge: {:?}",
            workspace.recovery_status()
        );
    }

    fn persisted_report_fixture() -> (TempDir, TempDir, Library, KnownWorkspace) {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let entry = lib.register_workspace(workspace_dir.path()).unwrap();
        std::fs::write(workspace_dir.path().join("baseline.md"), "# Baseline\n").unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.report().unwrap();
        let report_path = workspace.paths().report.clone();
        drop(workspace);
        assert!(report_path.is_file(), "baseline report was not persisted");
        (cfg, workspace_dir, lib, entry)
    }

    fn open_without_starting_recovery(
        lib: &Library,
        entry: KnownWorkspace,
    ) -> (Arc<Workspace>, RecoveryPlan) {
        open_without_starting_recovery_with_index_options(
            lib,
            entry,
            crate::index::IndexOpenOptions::default(),
        )
    }

    fn open_without_starting_recovery_with_index_options(
        lib: &Library,
        entry: KnownWorkspace,
        index_options: crate::index::IndexOpenOptions,
    ) -> (Arc<Workspace>, RecoveryPlan) {
        let chan_home = lib.config_path().parent().unwrap().to_path_buf();
        Workspace::open(
            entry,
            lib.walk_filter(),
            lib.transfer_max_bytes(),
            &chan_home,
            index_options,
        )
        .unwrap()
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn lazy_index_reopen_retains_the_model_cache_directory() {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let models = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let entry = lib.register_workspace(root.path()).unwrap();
        let (mut workspace, _plan) = open_without_starting_recovery_with_index_options(
            &lib,
            entry,
            crate::index::IndexOpenOptions {
                models_dir: models.path().to_path_buf(),
            },
        );
        let workspace = Arc::get_mut(&mut workspace).unwrap();
        assert!(workspace.index.take().is_some());
        assert!(workspace.index.get().is_none());
        assert_eq!(
            workspace.index().unwrap().models_dir_for_test(),
            models.path()
        );
    }

    #[test]
    fn open_recovery_pause_rejects_a_duplicate_root_without_poisoning() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (_reached, _release) = arm_open_recovery_pause_for_test(root.clone());

        let duplicate = std::panic::catch_unwind(|| {
            arm_open_recovery_pause_for_test(root.clone());
        });
        assert!(duplicate.is_err());

        let removed = OPEN_RECOVERY_PAUSES
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .remove(&root);
        assert!(removed.is_some());
    }

    #[test]
    fn persisted_report_recovery_survives_a_stopped_open_worker() {
        let (_cfg, root, lib, _entry) = persisted_report_fixture();
        std::fs::write(root.path().join("offline.md"), "# Offline\n").unwrap();
        let (worker_reached, worker_release) =
            arm_open_recovery_pause_for_test(root.path().canonicalize().unwrap());
        let workspace = lib.open_workspace(root.path()).unwrap();
        worker_reached
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("startup worker did not reach the pre-claim barrier");
        assert!(workspace.persisted_report_refresh_is_owed());

        let (stopped_tx, stopped_rx) = std::sync::mpsc::sync_channel(1);
        let workspace_for_stop = workspace.clone();
        let stopper = std::thread::spawn(move || {
            workspace_for_stop.stop_open_recovery();
            let _ = stopped_tx.send(());
        });
        if stopped_rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .is_err()
        {
            let _ = worker_release.send(());
            stopper.join().unwrap();
            panic!("startup worker did not stop at the pre-claim barrier");
        }
        stopper.join().unwrap();
        assert!(workspace.persisted_report_refresh_is_owed());

        let pass = workspace.begin_recovery().expect("open pass is pending");
        assert_eq!(pass.action, RecoveryAction::Reconcile);
        workspace.reconcile().unwrap();
        workspace.refresh_persisted_report_if_owed().unwrap();
        workspace
            .finish_recovery(pass, RecoveryOutcome::Complete)
            .unwrap();

        assert!(!workspace.persisted_report_refresh_is_owed());
        assert!(workspace
            .report()
            .unwrap()
            .files
            .iter()
            .any(|file| file.path == "offline.md"));
    }

    #[test]
    fn persisted_report_recovery_failure_stays_owed_and_requeues() {
        let (_cfg, _root, lib, entry) = persisted_report_fixture();
        let (workspace, _plan) = open_without_starting_recovery(&lib, entry);
        let pass = workspace.begin_recovery().expect("open pass is pending");
        workspace.reconcile().unwrap();
        arm_report_refresh_probe(workspace.root().to_path_buf(), true);

        let error = workspace
            .refresh_persisted_report_if_owed()
            .expect_err("injected refresh must fail");
        assert!(error
            .to_string()
            .contains("injected persisted report refresh failure"));
        workspace
            .finish_recovery(pass, RecoveryOutcome::Retry)
            .unwrap();

        assert!(workspace.persisted_report_refresh_is_owed());
        assert_eq!(workspace.recovery_status().pending, Some(pass));
        assert_eq!(take_report_refresh_attempts(workspace.root()), 1);
    }

    /// A reconcile outside a claimed pass, the convergence a watcher loss asks
    /// for, runs the pending open pass but must leave it pending while the
    /// persisted-report refresh is still owed.
    #[test]
    fn an_unclaimed_reconcile_leaves_the_persisted_report_refresh_pending() {
        let (_cfg, _root, lib, entry) = persisted_report_fixture();
        let (workspace, _plan) = open_without_starting_recovery(&lib, entry);
        assert!(workspace.recovery_status().pending.is_some());

        workspace.reconcile().unwrap();

        let recovery = workspace.recovery_status();
        assert!(
            recovery.pending.is_some(),
            "a reconcile must not clear the persisted-report refresh obligation: {recovery:?}"
        );
        assert!(recovery.active.is_none());
        assert!(!recovery.is_ready());
        assert!(workspace.persisted_report_refresh_is_owed());
    }

    #[test]
    fn startup_recovery_observation_retains_error_and_isolates_roots() {
        let (_healthy_cfg, healthy_root, healthy_lib, _entry) = persisted_report_fixture();
        let healthy = healthy_lib.open_workspace(healthy_root.path()).unwrap();
        healthy.join_open_recovery();
        let healthy_before = healthy.recovery_observation_for_test();

        let (_cfg, root, lib, _entry) = persisted_report_fixture();
        arm_report_refresh_probe(root.path().canonicalize().unwrap(), true);
        let workspace = lib.open_workspace(root.path()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while workspace.recovery_worker_running_for_test() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!workspace.recovery_worker_running_for_test());
        let status = workspace.recovery_status();
        let observed = workspace.recovery_observation_for_test();
        assert!(workspace.recovery_is_unowned(), "{status:?} {observed:?}");
        assert_eq!(status.pending.unwrap().action, RecoveryAction::Reconcile);
        assert!(
            observed
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("injected persisted report refresh failure")),
            "{observed:?}"
        );
        assert!(
            observed
                .events
                .iter()
                .any(|event| event.contains("finish") && event.contains("Retry")),
            "{observed:?}"
        );
        assert!(
            observed
                .events
                .iter()
                .any(|event| event == "worker exit panicking=false"),
            "{observed:?}"
        );
        let healthy_after = healthy.recovery_observation_for_test();
        assert_eq!(healthy_after.events, healthy_before.events);
        assert_eq!(healthy_after.last_result, healthy_before.last_result);
        assert_eq!(healthy_after.last_error, healthy_before.last_error);
        assert_eq!(take_report_refresh_attempts(workspace.root()), 1);
    }

    #[test]
    fn startup_recovery_observation_distinguishes_active_write_lock_wait() {
        let (_cfg, root, lib, _entry) = persisted_report_fixture();
        let (reached, release) =
            arm_open_recovery_pause_for_test(root.path().canonicalize().unwrap());
        let workspace = lib.open_workspace(root.path()).unwrap();
        reached
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("startup worker did not reach preclaim pause");
        let serial = workspace.write_serial.lock().unwrap();
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !workspace
            .recovery_observation_for_test()
            .events
            .iter()
            .any(|event| event == "reconcile before write_serial")
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let observed = workspace.recovery_observation_for_test();
        assert!(
            observed
                .events
                .iter()
                .any(|event| event == "reconcile before write_serial"),
            "{observed:?}"
        );
        assert!(
            !observed
                .events
                .iter()
                .any(|event| event == "reconcile acquired write_serial"),
            "{observed:?}"
        );
        assert!(workspace.recovery_status().active.is_some());
        assert!(workspace.recovery_worker_running_for_test());
        assert!(!workspace.recovery_is_unowned());
        drop(serial);
        workspace.join_open_recovery();
        assert!(workspace.recovery_status().is_ready());
    }

    #[test]
    fn persisted_report_recovery_refreshes_only_once() {
        let (_cfg, _root, lib, entry) = persisted_report_fixture();
        let (workspace, _plan) = open_without_starting_recovery(&lib, entry);
        let pass = workspace.begin_recovery().expect("open pass is pending");
        workspace.reconcile().unwrap();
        arm_report_refresh_probe(workspace.root().to_path_buf(), false);

        workspace.refresh_persisted_report_if_owed().unwrap();
        workspace
            .finish_recovery(pass, RecoveryOutcome::Complete)
            .unwrap();

        let later_generation = workspace.request_recovery(RecoveryAction::Reconcile);
        let later = workspace.begin_recovery().expect("later pass is pending");
        assert_eq!(later.generation, later_generation);
        workspace.reconcile().unwrap();
        workspace.refresh_persisted_report_if_owed().unwrap();
        workspace
            .finish_recovery(later, RecoveryOutcome::Complete)
            .unwrap();

        assert!(!workspace.persisted_report_refresh_is_owed());
        assert_eq!(take_report_refresh_attempts(workspace.root()), 1);
    }

    #[cfg(unix)]
    #[test]
    fn persisted_report_refresh_probe_uses_the_workspace_canonical_root() {
        use std::os::unix::fs::symlink;

        let cfg = TempDir::new().unwrap();
        let real_root = TempDir::new().unwrap();
        let raw_root = cfg.path().join("workspace-alias");
        symlink(real_root.path(), &raw_root).unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let entry = lib.register_workspace(&raw_root).unwrap();
        std::fs::write(real_root.path().join("baseline.md"), "# Baseline\n").unwrap();
        let workspace = lib.open_workspace(&raw_root).unwrap();
        workspace.report().unwrap();
        drop(workspace);

        let (workspace, _plan) = open_without_starting_recovery(&lib, entry);
        assert_ne!(workspace.root(), raw_root);
        arm_report_refresh_probe(workspace.root().to_path_buf(), false);
        workspace.refresh_persisted_report_if_owed().unwrap();

        assert_eq!(take_report_refresh_attempts(workspace.root()), 1);
    }

    #[test]
    fn persisted_report_refresh_restores_the_obligation_after_unwind() {
        let (_cfg, _root, lib, entry) = persisted_report_fixture();
        let (workspace, _plan) = open_without_starting_recovery(&lib, entry);
        arm_report_refresh_panic_probe(workspace.root().to_path_buf());

        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            workspace.refresh_persisted_report_if_owed().unwrap();
        }));
        assert!(unwind.is_err(), "the panic probe did not fire");
        assert!(workspace.persisted_report_refresh_is_owed());

        workspace
            .refresh_persisted_report_if_owed()
            .expect("the next claimant must be able to retry after an unwind");
        assert!(!workspace.persisted_report_refresh_is_owed());
        assert_eq!(take_report_refresh_attempts(workspace.root()), 2);
    }

    #[test]
    fn recovery_generation_signal_during_active_forces_follow_up() {
        let (_cfg, _root, workspace) = fixture();
        assert!(workspace.recovery_status().is_ready());

        let first_generation = workspace.request_policy_recovery(RecoveryAction::Reconcile);
        let first = workspace.begin_recovery().unwrap();
        assert_eq!(first.generation, first_generation);
        assert_eq!(first.action, RecoveryAction::Reconcile);

        let second_generation = workspace.request_policy_recovery(RecoveryAction::FullRebuild);
        assert!(second_generation > first_generation);
        let during = workspace.recovery_status();
        assert_eq!(during.active, Some(first));
        assert_eq!(
            during.pending,
            Some(RecoveryPass {
                generation: second_generation,
                action: RecoveryAction::FullRebuild,
            })
        );
        assert!(!during.is_ready());

        let after_first = workspace
            .finish_recovery(first, RecoveryOutcome::Complete)
            .unwrap();
        assert_eq!(after_first.completed_generation, first_generation);
        assert_eq!(
            after_first.required_action(),
            Some(RecoveryAction::FullRebuild)
        );

        let second = workspace.begin_recovery().unwrap();
        workspace
            .finish_recovery(second, RecoveryOutcome::Complete)
            .unwrap();
        assert!(workspace.recovery_status().is_ready());
    }

    #[test]
    fn readiness_projection_exposes_active_and_follow_up_generations() {
        let (_cfg, _root, workspace) = fixture();
        let first_generation = workspace.request_policy_recovery(RecoveryAction::Reconcile);
        let first = workspace.begin_recovery().unwrap();
        let required_generation = workspace.request_policy_recovery(RecoveryAction::FullRebuild);

        let readiness = workspace.readiness();
        assert_eq!(
            serde_json::to_value(readiness).unwrap(),
            serde_json::json!({
                "state": "recovering",
                "generation": required_generation.get(),
                "completed_generation": 0,
                "required_action": "full_rebuild",
                "active_generation": first_generation.get(),
                "pending_generation": required_generation.get(),
            })
        );

        workspace
            .finish_recovery(first, RecoveryOutcome::Complete)
            .unwrap();
    }

    #[test]
    fn recovery_generation_provider_errors_coalesce_one_pending_pass() {
        let (_cfg, _root, workspace) = fixture();
        workspace.request_recovery(RecoveryAction::Reconcile);
        let active = workspace.begin_recovery().unwrap();

        let pending_generation = workspace.request_recovery(RecoveryAction::Reconcile);
        assert_eq!(
            workspace.request_recovery(RecoveryAction::Reconcile),
            pending_generation
        );
        assert_eq!(
            workspace.request_recovery(RecoveryAction::FullRebuild),
            pending_generation
        );

        let status = workspace.recovery_status();
        assert_eq!(status.generation, pending_generation);
        assert_eq!(
            status.pending,
            Some(RecoveryPass {
                generation: pending_generation,
                action: RecoveryAction::FullRebuild,
            })
        );

        workspace
            .finish_recovery(active, RecoveryOutcome::Complete)
            .unwrap();
        let follow_up = workspace.begin_recovery().unwrap();
        assert_eq!(follow_up.generation, pending_generation);
        assert_eq!(follow_up.action, RecoveryAction::FullRebuild);
    }

    #[test]
    fn recovery_generation_policy_requests_advance_and_discard_stale_tag() {
        let (_cfg, _root, workspace) = fixture();
        let stale_generation = workspace.request_policy_recovery(RecoveryAction::Replay);
        let current_generation = workspace.request_policy_recovery(RecoveryAction::Reconcile);

        assert!(current_generation > stale_generation);
        assert_eq!(workspace.generation(), current_generation);
        let current = workspace.begin_recovery().unwrap();
        assert_eq!(current.generation, current_generation);
        assert_eq!(current.action, RecoveryAction::Reconcile);
        assert!(workspace
            .finish_recovery(
                RecoveryPass {
                    generation: stale_generation,
                    action: RecoveryAction::Replay,
                },
                RecoveryOutcome::Complete,
            )
            .is_err());
        assert_eq!(workspace.recovery_status().active, Some(current));
    }

    fn assert_waits_for_write_serial(
        workspace: &Arc<Workspace>,
        operation: impl FnOnce(Arc<Workspace>) + Send + 'static,
    ) {
        let guard = workspace.write_serial.lock().unwrap();
        let worker_workspace = Arc::clone(workspace);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (completed_tx, completed_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            operation(worker_workspace);
            completed_tx.send(()).unwrap();
        });

        started_rx.recv().unwrap();
        assert!(
            completed_rx
                .recv_timeout(std::time::Duration::from_millis(250))
                .is_err(),
            "derived-state mutation bypassed write_serial"
        );
        drop(guard);
        completed_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("derived-state mutation did not resume after write_serial released");
        worker.join().unwrap();
    }

    #[test]
    fn serialize_all_derived_mutations_share_write_serial() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "# a\nserial-token\n").unwrap();

        assert_waits_for_write_serial(&workspace, |workspace| {
            workspace.index_file("a.md").unwrap();
        });
        assert_waits_for_write_serial(&workspace, |workspace| {
            workspace.replay_pending_writes().unwrap();
        });
        assert_waits_for_write_serial(&workspace, |workspace| {
            workspace.reconcile().unwrap();
        });
        assert_waits_for_write_serial(&workspace, |workspace| {
            workspace.reindex(None).unwrap();
        });
    }

    #[test]
    fn oversized_incremental_index_declines_before_write_serial() {
        let (_cfg, root, workspace) = fixture();
        let path = root.path().join("oversized.md");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(TEXT_WRITE_LIMIT + 1)
            .unwrap();

        let guard = workspace.write_serial.lock().unwrap();
        let worker_workspace = Arc::clone(&workspace);
        let (completed_tx, completed_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = worker_workspace.index_file("oversized.md");
            completed_tx.send(result).unwrap();
        });

        let result = completed_rx.recv_timeout(std::time::Duration::from_millis(250));
        drop(guard);
        worker.join().unwrap();
        result
            .expect("oversized stat gate waited for write_serial")
            .unwrap();
        assert!(!workspace
            .graph()
            .unwrap()
            .files()
            .unwrap()
            .contains(&"oversized.md".to_string()));
    }

    struct ChannelWatchCallback(std::sync::Mutex<std::sync::mpsc::Sender<crate::WatchEvent>>);

    impl crate::WatchCallback for ChannelWatchCallback {
        fn on_event(&self, event: crate::WatchEvent) {
            let _ = self.0.lock().unwrap().send(event);
        }
    }

    #[test]
    fn serialize_report_mutation_uses_write_serial() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("report.md", "# before\n").unwrap();
        workspace.report().unwrap();

        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let callback: Arc<dyn crate::WatchCallback> =
            Arc::new(ChannelWatchCallback(std::sync::Mutex::new(event_tx)));
        let fan = ReportFanOut::new(
            callback,
            Arc::clone(&workspace.report),
            Arc::clone(&workspace.write_serial),
            Arc::clone(&workspace.persisted_report_refresh),
        );

        let guard = workspace.write_serial.lock().unwrap();
        workspace.write_text("report.md", "# after\n").unwrap();
        let generation = workspace.generation();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            fan.on_event(crate::WatchEvent::file(
                crate::WatchKind::Modified,
                "report.md",
                generation,
            ));
        });
        started_rx.recv().unwrap();
        assert!(
            event_rx
                .recv_timeout(std::time::Duration::from_millis(250))
                .is_err(),
            "report mutation bypassed write_serial"
        );
        drop(guard);
        event_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("report mutation did not resume after write_serial released");
        worker.join().unwrap();
    }

    #[test]
    fn a_watcher_loss_rescans_the_report_on_the_pass_it_requests() {
        let (_cfg, root, workspace) = fixture();
        await_recovery_ready(&workspace);
        workspace.write_text("seen.md", "# Seen\n").unwrap();
        workspace.report().unwrap();
        // Written behind the watcher's back: the loss below stands for the
        // event the provider dropped.
        std::fs::write(root.path().join("unseen.md"), "# Unseen\n").unwrap();
        let (event_tx, _event_rx) = std::sync::mpsc::channel();
        let callback: Arc<dyn crate::WatchCallback> =
            Arc::new(ChannelWatchCallback(std::sync::Mutex::new(event_tx)));
        let fan = ReportFanOut::new(
            callback,
            Arc::clone(&workspace.report),
            Arc::clone(&workspace.write_serial),
            Arc::clone(&workspace.persisted_report_refresh),
        );
        let listed = |workspace: &Workspace| {
            workspace
                .report()
                .unwrap()
                .files
                .iter()
                .any(|file| file.path == "unseen.md")
        };

        fan.on_event(crate::WatchEvent::loss(workspace.generation()));
        assert!(!listed(&workspace), "no event named unseen.md");

        // The pass the loss requests, claimed and run the way chan-server's
        // recovery coordinator runs it.
        let required = workspace.request_recovery(RecoveryAction::FullRebuild);
        let pass = workspace
            .begin_recovery()
            .expect("the loss's pass is pending");
        assert_eq!(pass.generation, required);
        workspace
            .run_full_rebuild_pass(
                pass,
                None,
                &crate::progress::NoProgress,
                SearchAggression::Balanced,
            )
            .unwrap();
        workspace.refresh_persisted_report_if_owed().unwrap();
        workspace
            .finish_recovery(pass, RecoveryOutcome::Complete)
            .unwrap();

        assert!(workspace.recovery_status().is_ready());
        assert!(
            listed(&workspace),
            "the recovery pass a watcher loss requested left the report stale"
        );
    }

    #[test]
    fn a_watcher_loss_during_a_report_refresh_leaves_the_refresh_owed() {
        let (_cfg, _root, workspace) = fixture();
        await_recovery_ready(&workspace);
        workspace.report().unwrap();
        let (event_tx, _event_rx) = std::sync::mpsc::channel();
        let callback: Arc<dyn crate::WatchCallback> =
            Arc::new(ChannelWatchCallback(std::sync::Mutex::new(event_tx)));
        let fan = ReportFanOut::new(
            callback,
            Arc::clone(&workspace.report),
            Arc::clone(&workspace.write_serial),
            Arc::clone(&workspace.persisted_report_refresh),
        );

        // A refresh claimed before the loss arrived, whose scan may predate
        // the events the provider dropped.
        *workspace.persisted_report_refresh.lock().unwrap() = PersistedReportRefresh::Refreshing;
        let mut refresh = PersistedReportRefreshGuard {
            state: &workspace.persisted_report_refresh,
            settled: false,
        };
        fan.on_event(crate::WatchEvent::loss(workspace.generation()));
        refresh.settled = true;
        drop(refresh);

        assert!(
            workspace.persisted_report_refresh_is_owed(),
            "a refresh that overlapped a watcher loss settled the obligation"
        );
    }

    /// A watcher loss during a refresh keeps the refresh exclusive: a second
    /// caller is refused while the first still runs, rather than starting a
    /// rescan beside it.
    #[test]
    fn a_watcher_loss_during_a_report_refresh_keeps_it_exclusive() {
        let (_cfg, _root, workspace) = fixture();
        await_recovery_ready(&workspace);
        workspace.report().unwrap();
        let (event_tx, _event_rx) = std::sync::mpsc::channel();
        let callback: Arc<dyn crate::WatchCallback> =
            Arc::new(ChannelWatchCallback(std::sync::Mutex::new(event_tx)));
        let fan = ReportFanOut::new(
            callback,
            Arc::clone(&workspace.report),
            Arc::clone(&workspace.write_serial),
            Arc::clone(&workspace.persisted_report_refresh),
        );

        *workspace.persisted_report_refresh.lock().unwrap() = PersistedReportRefresh::Refreshing;
        let refresh = PersistedReportRefreshGuard {
            state: &workspace.persisted_report_refresh,
            settled: false,
        };
        fan.on_event(crate::WatchEvent::loss(workspace.generation()));
        let second = workspace.refresh_persisted_report_if_owed();
        assert!(
            second
                .as_ref()
                .is_err_and(|error| error.to_string().contains("already running")),
            "a second refresh started beside the first after a watcher loss: {second:?}"
        );
        drop(refresh);
    }

    #[test]
    fn serialize_queries_and_file_streams_remain_lock_free() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_text("query.md", "# query\nlock-free-token\n")
            .unwrap();
        workspace.index_file("query.md").unwrap();
        workspace.report().unwrap();

        let guard = workspace.write_serial.lock().unwrap();
        let worker_workspace = Arc::clone(&workspace);
        let (completed_tx, completed_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            assert_eq!(
                worker_workspace.read_text("query.md").unwrap(),
                "# query\nlock-free-token\n"
            );
            let bytes = worker_workspace
                .read_bytes_bounded("query.md")
                .unwrap()
                .collect::<Result<Vec<_>>>()
                .unwrap()
                .concat();
            assert_eq!(bytes, b"# query\nlock-free-token\n");
            assert!(!worker_workspace
                .search(
                    "lock-free-token",
                    &SearchOpts {
                        mode: crate::SearchMode::Bm25,
                        limit: 10,
                        scope: None,
                    },
                )
                .unwrap()
                .hits
                .is_empty());
            assert!(!worker_workspace
                .graph()
                .unwrap()
                .files()
                .unwrap()
                .is_empty());
            assert!(worker_workspace.report_if_available().unwrap().is_some());
            completed_tx.send(()).unwrap();
        });
        completed_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("query or file stream waited for write_serial");
        drop(guard);
        worker.join().unwrap();
    }

    #[test]
    fn write_then_read_text_round_trips() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a.md", "hello").unwrap();
        assert_eq!(workspace.read_text("notes/a.md").unwrap(), "hello");
    }

    #[test]
    fn bounded_reader_reports_shrink_instead_of_short_success() {
        let (_cfg, root, workspace) = fixture();
        let path = root.path().join("shrinking.bin");
        std::fs::File::create(&path)
            .unwrap()
            .set_len((BINARY_STREAM_CHUNK_SIZE * 24) as u64)
            .unwrap();
        let mut reader = workspace.read_bytes_bounded("shrinking.bin").unwrap();
        assert_eq!(
            reader.next().unwrap().unwrap().len(),
            BINARY_STREAM_CHUNK_SIZE
        );

        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(0)
            .unwrap();

        let remainder: Vec<_> = reader.collect();
        assert!(
            remainder.iter().any(Result::is_err),
            "a short body would disagree with the declared open-time size"
        );
    }

    #[test]
    fn read_text_sniffs_unknown_extension_text() {
        // B11: the editable-text gate falls back to a content sniff for
        // files the extension classifier types as Other. A UTF-8,
        // NUL-free `.service` file opens; a NUL-bearing one does not.
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("app.service"), "[Unit]\nX=1\n").unwrap();
        std::fs::write(root.path().join("blob.weird"), [b'o', b'k', 0u8, 9]).unwrap();

        assert!(workspace.sniff_is_text("app.service"));
        assert_eq!(workspace.read_text("app.service").unwrap(), "[Unit]\nX=1\n");

        assert!(!workspace.sniff_is_text("blob.weird"));
        assert!(matches!(
            workspace.read_text("blob.weird"),
            Err(ChanError::NotEditableText(_))
        ));
    }

    #[test]
    fn rename_log_redirect_closes_chains_without_resolving_destination_keys() {
        let mut log = HashMap::new();
        redirect(&mut log, "a", "b");
        redirect(&mut log, "b", "c");
        assert_eq!(
            log,
            HashMap::from([
                ("a".to_string(), "c".to_string()),
                ("b".to_string(), "c".to_string()),
            ])
        );

        redirect(&mut log, "d", "a");
        assert_eq!(
            log,
            HashMap::from([
                ("a".to_string(), "c".to_string()),
                ("b".to_string(), "c".to_string()),
                ("d".to_string(), "a".to_string()),
            ])
        );
    }

    #[test]
    fn rename_log_persists_across_workspace_reopen() {
        // Simulate "process kill after a rename, restart": rename
        // A.md -> B.md once, drop the workspace (and so the in-memory
        // log), then re-open. The persisted sidecar must hydrate
        // the new in-memory log so a subsequent rename B.md -> C.md
        // still knows that A.md once mapped to B.md.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();

        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        // Resolve paths after register so the lookup uses the
        // registry-assigned metadata key rather than guessing from
        // the path.
        let paths = lib.workspace_paths_for(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.write_text("A.md", "# A\n").unwrap();
        workspace.rename_with_link_rewrite("A.md", "B.md").unwrap();

        // Sidecar must exist with the (A -> B) entry.
        let log_path = paths.graph_dir.join(RENAME_LOG_FILE);
        assert!(
            log_path.exists(),
            "rename_log.json should exist after first rename"
        );
        let raw = std::fs::read(&log_path).unwrap();
        let parsed: std::collections::HashMap<String, String> =
            serde_json::from_slice(&raw).unwrap();
        assert_eq!(parsed.get("A.md").map(String::as_str), Some("B.md"));

        // Drop and re-open: in-memory log starts empty, hydrates
        // from the sidecar.
        drop(workspace);
        let workspace2 = lib.open_workspace(workspace_dir.path()).unwrap();
        {
            let mem = workspace2.rename_log.lock().unwrap();
            assert_eq!(
                mem.get("A.md").map(String::as_str),
                Some("B.md"),
                "rename log should reload from disk: {:?}",
                *mem,
            );
        }
        // A follow-up rename transitively updates both old and new
        // names so the entry rewrite covers the cross-process chain.
        workspace2.rename_with_link_rewrite("B.md", "C.md").unwrap();
        {
            let mem = workspace2.rename_log.lock().unwrap();
            assert_eq!(mem.get("A.md").map(String::as_str), Some("C.md"));
            assert_eq!(mem.get("B.md").map(String::as_str), Some("C.md"));
        }
        let raw2 = std::fs::read(&log_path).unwrap();
        let parsed2: std::collections::HashMap<String, String> =
            serde_json::from_slice(&raw2).unwrap();
        assert_eq!(parsed2.get("A.md").map(String::as_str), Some("C.md"));
        assert_eq!(parsed2.get("B.md").map(String::as_str), Some("C.md"));

        // A successful reindex clears both the in-memory map and the
        // sidecar so a stale name doesn't outlive its usefulness.
        workspace2.reindex(None).unwrap();
        assert!(workspace2.rename_log.lock().unwrap().is_empty());
        assert!(
            !log_path.exists(),
            "rename_log.json should be removed after reindex",
        );
    }

    /// The rename log's revision reads 0 on a fresh workspace and stays
    /// there through a planned rename's record, and each of the one-call
    /// rename's two changes of the log moves it by two: its mapped arm, for
    /// a file, and its append, for an empty folder, whose mapping is empty.
    #[test]
    fn rename_log_changes_outside_a_record_move_its_revision_by_two() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &["empty"],
            &[("planned.md", b"# planned\n"), ("file.md", b"# file\n")],
        );
        let revision = || workspace.rename_log_revision.load(Ordering::Acquire);

        let fresh = revision();
        record_rename(&workspace, "planned.md", "recorded.md");
        let after_record = revision();
        let mapped = workspace
            .rename_with_link_rewrite("file.md", "moved.md")
            .unwrap();
        let after_mapped = revision();
        let appended = workspace
            .rename_with_link_rewrite("empty", "emptied")
            .unwrap();
        let after_append = revision();
        let (memory, disk) = rename_log_maps(&workspace);

        assert_eq!(fresh, 0);
        assert_eq!(after_record, 0, "a record moved the revision");
        assert_eq!(
            mapped.renamed,
            [("file.md".to_string(), "moved.md".to_string())]
        );
        assert_eq!(
            after_mapped, 2,
            "the one-call rename's mapped arm did not move the revision by two"
        );
        assert_eq!(
            appended.renamed,
            [("empty".to_string(), "emptied".to_string())]
        );
        assert_eq!(
            after_append, 4,
            "the one-call rename's append did not move the revision by two"
        );
        let log = HashMap::from([
            ("planned.md".to_string(), "recorded.md".to_string()),
            ("file.md".to_string(), "moved.md".to_string()),
            ("empty".to_string(), "emptied".to_string()),
        ]);
        assert_eq!((memory, disk), (log.clone(), Some(log)));
    }

    /// A full rebuild empties the rename log and removes its sidecar only
    /// where the log's revision, sampled before its graph walk, was even and
    /// nothing moved it since. A revision odd across the whole pass (a
    /// publication reserved) keeps both and is left as it was; a change of
    /// the log once the graph is installed keeps both, its pair beside the
    /// earlier one, and the revision moved by that change alone; a stable
    /// pass clears both and moves the revision by two, and has done so when
    /// it passes its clear, still holding `write_serial`.
    #[test]
    fn a_rebuild_clears_the_rename_log_only_across_a_stable_pass() {
        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &[], &[("a.md", b"# a\n")]);
        record_rename(&workspace, "a.md", "b.md");
        let revision = || workspace.rename_log_revision.load(Ordering::Acquire);
        let one = HashMap::from([("a.md".to_string(), "b.md".to_string())]);
        let recorded = rename_log_maps(&workspace);
        let start = revision();
        assert_eq!(recorded, (one.clone(), Some(one.clone())));
        assert_eq!(start, 0);

        // A publication reserved across the whole pass.
        workspace.rename_log_revision.fetch_add(1, Ordering::AcqRel);
        workspace.reindex(None).unwrap();
        let reserved = rename_log_maps(&workspace);
        let reserved_revision = revision();
        workspace.rename_log_revision.fetch_add(1, Ordering::AcqRel);
        assert_eq!(
            reserved,
            (one.clone(), Some(one.clone())),
            "a rebuild cleared the rename log across a reserved publication"
        );
        assert_eq!(reserved_revision, start + 1);

        // A change of the log once the rebuilt graph is installed.
        let settled = revision();
        let changer = Arc::clone(&workspace);
        let hook = rebuild_hooks::at(&workspace, rebuild_hooks::Step::AfterGraph, move || {
            changer.rename_log_append("c.md", "d.md");
        });
        workspace.reindex(None).unwrap();
        drop(hook);
        let changed = rename_log_maps(&workspace);
        let changed_revision = revision();
        let two = HashMap::from([
            ("a.md".to_string(), "b.md".to_string()),
            ("c.md".to_string(), "d.md".to_string()),
        ]);
        assert_eq!(
            changed,
            (two.clone(), Some(two)),
            "a rebuild cleared the rename log across a change made during its pass"
        );
        assert_eq!(changed_revision, settled + 2);

        // A stable pass, seen from its step after the clear.
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let serial = Arc::clone(&workspace.write_serial);
        let sidecar = workspace.paths.graph_dir.join(RENAME_LOG_FILE);
        let hook = rebuild_hooks::at(&workspace, rebuild_hooks::Step::AfterClear, move || {
            let serial_held = serial.try_lock().is_err();
            seen_tx.send((serial_held, sidecar.exists())).unwrap();
        });
        workspace.reindex(None).unwrap();
        drop(hook);
        let seen = seen_rx.try_recv();
        let cleared = rename_log_maps(&workspace);
        let cleared_revision = revision();
        assert_eq!(
            seen,
            Ok((true, false)),
            "after its clear the rebuild held write_serial (true) and no sidecar was left (false)"
        );
        assert_eq!(cleared, (HashMap::new(), None));
        assert_eq!(cleared_revision, changed_revision + 2);
    }

    #[test]
    fn needs_rebuild_flag_tracks_marker() {
        // Pre-stamp the rebuild.inprogress marker as if a prior
        // reindex had been killed between graph rebuild and BM25
        // commit. Workspace::open must schedule a full rebuild without
        // performing it on the caller.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();

        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        // Stamp the marker AFTER register so the metadata key is
        // known. Open then drop the workspace once to let the metadata
        // skeleton (graph_dir) come into existence before we plant
        // the marker; otherwise create_dir_all does the same work
        // but explicit-open is the production code path.
        let paths = lib.workspace_paths_for(workspace_dir.path()).unwrap();
        std::fs::create_dir_all(&paths.graph_dir).unwrap();
        let marker = paths.graph_dir.join(REBUILD_MARKER);
        std::fs::write(&marker, b"started_at = 1\n").unwrap();

        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        await_recovery_ready(&workspace);
        assert!(
            !workspace.needs_rebuild(),
            "startup recovery should clear needs_rebuild()",
        );
        assert!(
            !marker.exists(),
            "marker file should be gone after a clean reindex",
        );

        // Sanity: a fresh workspace without a marker reports false from
        // the start so consumers don't reindex every time they open
        // a known-clean workspace.
        let workspace2_dir = TempDir::new().unwrap();
        lib.register_workspace(workspace2_dir.path()).unwrap();
        let workspace2 = lib.open_workspace(workspace2_dir.path()).unwrap();
        assert!(!workspace2.needs_rebuild());
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "recovery-worker begin-probe timing is sensitive to macOS CI scheduling; recovery correctness is covered by the other recovery tests on all platforms"
    )]
    fn stopping_seeded_full_rebuild_releases_workspace_for_reopen() {
        use std::sync::mpsc::RecvTimeoutError;
        use std::time::Duration;

        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let root = workspace_dir.path();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let registered_root = lib.register_workspace(root).unwrap().root_path;
        std::fs::write(root.join("a.md"), "# A\nbody\n").unwrap();
        let paths = lib.workspace_paths_for(root).unwrap();
        std::fs::create_dir_all(&paths.graph_dir).unwrap();
        std::fs::write(
            paths.graph_dir.join(REBUILD_MARKER),
            b"started_at = simulated\n",
        )
        .unwrap();

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        arm_open_rebuild_probe(registered_root, started_tx, release_rx);
        let workspace = lib.open_workspace(root).unwrap();
        started_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("seeded full rebuild did not begin");

        let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
        let workspace_for_stop = Arc::clone(&workspace);
        let stopper = std::thread::spawn(move || {
            workspace_for_stop.stop_open_recovery();
            let _ = stopped_tx.send(());
        });
        let stopped = stopped_rx.recv_timeout(Duration::from_millis(500));
        if stopped == Err(RecvTimeoutError::Timeout) {
            let _ = release_tx.send(());
        }
        stopper.join().unwrap();
        assert!(
            stopped.is_ok(),
            "startup full rebuild ignored the recovery worker stop signal"
        );

        let weak = Arc::downgrade(&workspace);
        drop(workspace);
        assert_eq!(
            weak.strong_count(),
            0,
            "stopped recovery worker retained the workspace"
        );
        assert!(
            crate::lock::is_free(&paths.lock),
            "stopped recovery worker retained the workspace flock"
        );

        let reopened = lib
            .open_workspace(root)
            .expect("workspace should reopen immediately after recovery teardown");
        reopened.stop_open_recovery();
    }

    /// A test's end of one armed index-teardown barrier. Dropping it lets the
    /// teardown go on and waits, within the barrier's budget, for the thread
    /// that ran it to exit, so a failed assertion strands no thread and no
    /// temporary directory is removed under a teardown still running.
    struct IndexTeardownBarrier {
        root: std::path::PathBuf,
        reached: std::sync::mpsc::Receiver<()>,
        release: Option<std::sync::mpsc::SyncSender<()>>,
        exited: std::sync::mpsc::Receiver<()>,
    }

    impl IndexTeardownBarrier {
        fn arm(root: &std::path::Path) -> Self {
            let (reached_tx, reached) = std::sync::mpsc::sync_channel(1);
            let (release, release_rx) = std::sync::mpsc::sync_channel(1);
            let (exited_tx, exited) = std::sync::mpsc::sync_channel(1);
            let replaced = INDEX_TEARDOWN_PAUSES
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    root.to_path_buf(),
                    IndexTeardownPause {
                        reached: reached_tx,
                        release: release_rx,
                        exited: exited_tx,
                    },
                );
            assert!(
                replaced.is_none(),
                "index teardown barrier already armed for {}",
                root.display()
            );
            Self {
                root: root.to_path_buf(),
                reached,
                release: Some(release),
                exited,
            }
        }

        fn wait_reached(&self) {
            self.reached
                .recv_timeout(INDEX_TEARDOWN_PAUSE_BUDGET)
                .expect("no teardown reached the index barrier");
        }

        /// Let the teardown go on and wait for its thread to exit; true when
        /// it exited within the budget. A barrier no teardown reached is
        /// disarmed, which reads as an exit at once.
        fn release_and_join(&mut self) -> bool {
            self.release = None;
            if let Some(pauses) = INDEX_TEARDOWN_PAUSES.get() {
                pauses
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&self.root);
            }
            self.exited.recv_timeout(INDEX_TEARDOWN_PAUSE_BUDGET)
                == Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        }
    }

    impl Drop for IndexTeardownBarrier {
        fn drop(&mut self) {
            self.release_and_join();
        }
    }

    /// What the rest of the process sees of a workspace whose last handle is
    /// gone and whose index is about to be torn down.
    #[derive(Debug, PartialEq, Eq)]
    struct AtIndexTeardown {
        workspace_upgrades: bool,
        index_writer_held: bool,
        direct_admission: String,
        library_open: String,
    }

    #[derive(Clone, Copy)]
    enum FinalOwner {
        OrdinaryThread,
        StartupRecoveryWorker,
    }

    const TEARDOWN_NOTE: &str = "# teardown\nadmission-teardown-token stays searchable\n";

    /// A same-root open admitted while the previous handle's index writer is
    /// still alive finds that writer's lock held and cannot recover its
    /// index, so admission has to outlast the index. `owner` is the thread
    /// that drops the last handle and so runs the teardown.
    fn assert_admission_outlives_index_teardown(owner: FinalOwner) {
        let cfg = TempDir::new().unwrap();
        let root_dir = TempDir::new().unwrap();
        let root = root_dir.path().canonicalize().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(&root).unwrap();
        let paths = lib.workspace_paths_for(&root).unwrap();
        let initial = lib.open_workspace(&root).unwrap();
        initial.stop_open_recovery();
        initial.write_text("note.md", TEARDOWN_NOTE).unwrap();
        initial.reindex(None).unwrap();
        assert!(initial.recovery_status().is_ready());

        let (old, worker_release) = match owner {
            FinalOwner::OrdinaryThread => (initial, None),
            FinalOwner::StartupRecoveryWorker => {
                drop(initial);
                let (reached, release) = arm_open_recovery_pause_for_test(root.clone());
                let old = lib.open_workspace(&root).unwrap();
                reached
                    .recv_timeout(std::time::Duration::from_secs(20))
                    .expect("the startup worker did not reach its claim");
                // The worker's join handle stays in its slot, so the teardown
                // it runs meets its own thread there.
                assert!(old.recovery_worker.worker.lock().unwrap().is_some());
                (old, Some(release))
            }
        };
        let indexed_docs = old.index.get().map(|index| index.stats().indexed_docs);
        assert!(
            indexed_docs.is_some_and(|docs| docs > 0),
            "the old index is not initialized and populated: {indexed_docs:?}"
        );
        let mut barrier = IndexTeardownBarrier::arm(old.root());
        let weak = Arc::downgrade(&old);
        let dropper = match worker_release {
            Some(release) => {
                drop(old);
                assert_eq!(
                    weak.strong_count(),
                    1,
                    "the startup worker does not hold the last handle"
                );
                release.send(()).unwrap();
                None
            }
            None => {
                assert_eq!(Arc::strong_count(&old), 1);
                Some(std::thread::spawn(move || drop(old)))
            }
        };

        barrier.wait_reached();
        let observed = AtIndexTeardown {
            workspace_upgrades: weak.upgrade().is_some(),
            index_writer_held: Index::open(&root, &paths.index)
                .err()
                .is_some_and(|error| format!("{error:?}").contains("LockBusy")),
            direct_admission: match WorkspaceLock::acquire(&paths.lock, &root) {
                Ok(lock) => {
                    drop(lock);
                    "admitted".to_string()
                }
                Err(error) => format!("refused: {error:?}"),
            },
            library_open: match lib.open_workspace(&root) {
                Ok(admitted) => {
                    admitted.stop_open_recovery();
                    "admitted".to_string()
                }
                Err(error) => format!("refused: {error:?}"),
            },
        };
        assert_eq!(
            observed,
            AtIndexTeardown {
                workspace_upgrades: false,
                index_writer_held: true,
                direct_admission: "refused: WorkspaceAlreadyOpen".to_string(),
                library_open: "refused: WorkspaceAlreadyOpen".to_string(),
            },
            "admission was given up before the index teardown"
        );

        assert!(
            barrier.release_and_join(),
            "the thread running the teardown did not exit"
        );
        if let Some(dropper) = dropper {
            dropper.join().unwrap();
        }
        assert!(
            crate::lock::is_free(&paths.lock),
            "a finished teardown kept admission"
        );

        let reopened = lib
            .open_workspace(&root)
            .expect("the root reopens once the teardown is over");
        let indexed_docs = reopened.index.get().map(|index| index.stats().indexed_docs);
        assert!(
            indexed_docs.is_some_and(|docs| docs > 0),
            "the reopen did not get the populated index: {indexed_docs:?}"
        );
        await_recovery_ready(&reopened);
        let recovery = reopened.recovery_observation_for_test();
        assert!(
            recovery.events.front().is_some_and(|plan| {
                plan.contains("readiness=Populated") && plan.contains("action=Some(Reconcile)")
            }),
            "the reopen did not plan an ordinary reconcile: {recovery:?}"
        );
        assert_eq!(recovery.last_error, None, "{recovery:?}");
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        let hits = reopened.search("admission-teardown-token", &opts).unwrap();
        assert!(hits.hits.iter().any(|hit| hit.path == "note.md"));
        assert_eq!(reopened.read_text("note.md").unwrap(), TEARDOWN_NOTE);
    }

    #[test]
    fn admission_outlives_index_teardown_run_by_an_ordinary_thread() {
        assert_admission_outlives_index_teardown(FinalOwner::OrdinaryThread);
    }

    #[test]
    fn admission_outlives_index_teardown_run_by_the_startup_worker() {
        assert_admission_outlives_index_teardown(FinalOwner::StartupRecoveryWorker);
    }

    /// Snapshot of the queryable end state of a workspace. Two workspaces
    /// (or two states of the same workspace) are "converged" when these
    /// fields match: same graph node set, same search results for a
    /// known token. Used by the crash-recovery tests below as a
    /// convergence oracle.
    #[derive(Debug, PartialEq, Eq)]
    struct RecoveryState {
        graph_files: Vec<String>,
        hit_paths: Vec<String>,
    }

    fn capture_recovery_state(workspace: &Workspace, probe_token: &str) -> RecoveryState {
        let mut graph_files = workspace.graph().unwrap().files().unwrap();
        graph_files.sort();
        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 100,
            scope: None,
        };
        let mut hit_paths: Vec<String> = workspace
            .search(probe_token, &opts)
            .unwrap()
            .hits
            .into_iter()
            .map(|h| h.path)
            .collect();
        hit_paths.sort();
        hit_paths.dedup();
        RecoveryState {
            graph_files,
            hit_paths,
        }
    }

    /// Stand up a workspace with a fixed content set so the
    /// crash-recovery tests can compare "what a clean reindex
    /// produces" against "what a post-crash reindex produces."
    fn populate_recoverable_workspace(lib: &Library, root: &std::path::Path) -> &'static str {
        let workspace = lib.open_workspace(root).unwrap();
        workspace
            .write_text("alpha.md", "# alpha\n[[beta]] crash-probe-token in alpha\n")
            .unwrap();
        workspace
            .write_text("beta.md", "# beta\nback to [[alpha]]\n")
            .unwrap();
        workspace
            .write_text("notes/sub.md", "# sub\ncrash-probe-token here too\n")
            .unwrap();
        "crash-probe-token"
    }

    #[test]
    fn reindex_converges_after_marker_only_crash() {
        // Simulate the simplest crash shape: previous run finished
        // building the index but died before clearing the marker.
        // The recovery action ("reindex once more") must produce the
        // same end state as the original clean build. If it does
        // not, recovery is destructive (loses data) or non-idempotent
        // (visible churn between two equivalent states).
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let probe = populate_recoverable_workspace(&lib, workspace_dir.path());
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.reindex(None).unwrap();
        let baseline = capture_recovery_state(&workspace, probe);
        drop(workspace);

        // Plant the marker as if the previous reindex had not
        // managed to clear it. Don't touch any other state; we want
        // to isolate the "marker present, store intact" recovery.
        let paths = lib.workspace_paths_for(workspace_dir.path()).unwrap();
        let marker = paths.graph_dir.join(REBUILD_MARKER);
        std::fs::write(&marker, b"started_at = simulated\n").unwrap();

        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        await_recovery_ready(&workspace);
        assert!(
            !workspace.needs_rebuild(),
            "background reindex must clear the flag"
        );
        let recovered = capture_recovery_state(&workspace, probe);
        assert_eq!(
            recovered, baseline,
            "post-crash reindex must converge to the clean-build state",
        );
    }

    #[test]
    fn reindex_converges_after_partial_index_corruption() {
        // Harder crash shape: previous run died between the graph
        // commit and the BM25 commit. We simulate by tearing down
        // the on-disk BM25 segments and re-stamping the marker,
        // leaving the graph DB intact. Reopening must surface the
        // marker, and a follow-up reindex must rebuild BM25 to the
        // same shape as a clean build.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let probe = populate_recoverable_workspace(&lib, workspace_dir.path());
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.reindex(None).unwrap();
        let baseline = capture_recovery_state(&workspace, probe);
        drop(workspace);

        // Simulate the crash: nuke the on-disk BM25 dir + plant
        // the marker. The graph DB stays (graph rebuild ran first
        // and committed), index config stays, vector store stays.
        let paths = lib.workspace_paths_for(workspace_dir.path()).unwrap();
        let bm25_dir = paths.index.join("bm25");
        if bm25_dir.exists() {
            std::fs::remove_dir_all(&bm25_dir).unwrap();
        }
        std::fs::create_dir_all(&paths.graph_dir).unwrap();
        std::fs::write(
            paths.graph_dir.join(REBUILD_MARKER),
            b"started_at = simulated\n",
        )
        .unwrap();

        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        await_recovery_ready(&workspace);
        let recovered = capture_recovery_state(&workspace, probe);
        assert_eq!(
            recovered, baseline,
            "post-crash reindex must rebuild BM25 to the same shape",
        );
        assert!(!workspace.needs_rebuild());
    }

    #[test]
    fn reset_workspace_completes_after_partial_wipe() {
        // Simulate "reset_workspace crashed after wiping some subsystem
        // dirs but before getting to others." Calling reset_workspace
        // again must complete the wipe without erroring on the
        // already-missing dirs. Resumability of destructive ops is
        // load-bearing: a UI that retries on transient failure
        // would otherwise refuse to ever cleanly reset.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        {
            let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
            workspace.write_text("a.md", "alpha\n").unwrap();
            workspace.reindex(None).unwrap();
            workspace.put_session("win-1", b"layout").unwrap();
        }

        let paths = lib.workspace_paths_for(workspace_dir.path()).unwrap();
        assert!(paths.index.exists());
        assert!(paths.graph_db.parent().unwrap().exists());
        assert!(paths.sessions.exists());

        // Simulate the crash: index + sessions removed, graph still
        // there. reset_workspace(State) must mop up the rest without
        // tripping over the missing dirs.
        std::fs::remove_dir_all(&paths.index).unwrap();
        std::fs::remove_dir_all(&paths.sessions).unwrap();
        assert!(paths.graph_db.parent().unwrap().exists());

        let report = lib
            .reset_workspace(workspace_dir.path(), crate::ResetMode::State)
            .unwrap();
        // removed_entries reflects what THIS reset actually wiped;
        // we don't pin a number, only that the operation completed
        // and the post-condition is a clean state.
        let _ = report;
        assert!(!paths.index.exists());
        assert!(!paths.graph_db.parent().unwrap().exists());
        assert!(!paths.sessions.exists());

        // Registry row survives a State-mode reset (Everything would
        // drop it). The workspace is reopenable and reindexes from
        // scratch with no leaked state.
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.reindex(None).unwrap();
        assert!(!workspace.needs_rebuild());
    }

    #[test]
    fn reindex_consumes_pending_rename_log_after_reopen() {
        // Cross-process rename chain: a rename produces a durable
        // log entry; if the process dies before the next reindex,
        // the next open hydrates that log and the next reindex must
        // converge the graph to the post-rename tree. End state must
        // match what a clean build of the renamed tree would produce.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let probe = "rename-recovery-token";
        {
            let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
            workspace
                .write_text("orig.md", &format!("# orig\n{probe} body\n"))
                .unwrap();
            workspace.reindex(None).unwrap();
            workspace
                .rename_with_link_rewrite("orig.md", "renamed.md")
                .unwrap();
        }
        // After drop, the rename_log sidecar must still be present.
        let paths = lib.workspace_paths_for(workspace_dir.path()).unwrap();
        let log_path = paths.graph_dir.join(RENAME_LOG_FILE);
        assert!(
            log_path.exists(),
            "rename_log must persist across drop so the next process can replay it",
        );

        // Reopen + reindex; the recovered state must show the
        // renamed file and only the renamed file, with no trace of
        // the original.
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.reindex(None).unwrap();
        let recovered = capture_recovery_state(&workspace, probe);
        assert!(
            recovered.graph_files.iter().any(|f| f == "renamed.md"),
            "graph must reflect the renamed path: {:?}",
            recovered.graph_files,
        );
        assert!(
            !recovered.graph_files.iter().any(|f| f == "orig.md"),
            "graph must not retain the pre-rename path: {:?}",
            recovered.graph_files,
        );
        assert_eq!(
            recovered.hit_paths,
            vec!["renamed.md".to_string()],
            "search must hit only the renamed file",
        );
        assert!(
            !log_path.exists(),
            "rename_log must be cleared after a successful reindex",
        );
    }

    #[test]
    fn pending_writes_journal_is_empty_on_a_clean_path() {
        // A successful index_file must leave no trace in the
        // journal: enter -> record -> graph -> index -> clear.
        // Without this, every save would leak a journal entry and
        // the next open would always flag needs_replay_writes.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.write_text("a.md", "# a\nbody\n").unwrap();
        workspace.index_file("a.md").unwrap();
        assert!(workspace.pending_writes().is_empty());
        assert!(!workspace.needs_replay_writes());

        // Persisted form: the JSON file should be gone (empty map
        // is serialized as "no file" so the journal dir stays
        // visually clean across normal use).
        let paths = lib.workspace_paths_for(workspace_dir.path()).unwrap();
        assert!(!paths.graph_dir.join(PENDING_WRITES_FILE).exists());
    }

    #[test]
    fn write_text_does_not_wait_for_indexer_serial_lock() {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();

        // Hold the indexer serialization lock, then race a small write
        // against it. write_text must NOT acquire write_serial, so the
        // write completes while we still hold the guard.
        //
        // The recv timeout is a DEADLOCK BACKSTOP, not a latency budget.
        // If write_text wrongly took write_serial it would block forever
        // (we hold the lock), so the test needs *some* ceiling to fail
        // instead of hang. It is deliberately generous so scheduling jitter on
        // a loaded CI runner cannot trip a false failure. A correct write
        // finishes in microseconds; only the bug path approaches this ceiling.
        let guard = workspace.write_serial.lock().unwrap();
        let workspace_for_write = workspace.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            workspace_for_write
                .write_text("fast.md", "# fast\nbody\n")
                .unwrap();
            tx.send(()).unwrap();
        });

        let completed = rx.recv_timeout(std::time::Duration::from_secs(10));
        drop(guard);
        writer.join().unwrap();
        completed.expect("write_text blocked on the indexer serial lock (deadlock backstop hit)");
        assert_eq!(workspace.read_text("fast.md").unwrap(), "# fast\nbody\n");
    }

    #[test]
    fn pending_writes_journal_replay_converges_after_simulated_crash() {
        // Simulate the crash window: a journal entry is left behind
        // as if index_file had committed graph but died before the
        // search index commit (or before journal_clear). Reopen,
        // verify the flag, replay, verify convergence.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let probe = "pending-recovery-token";
        {
            let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
            workspace
                .write_text("a.md", &format!("# a\n{probe} body\n"))
                .unwrap();
            // Stamp a journal entry as if index_file had crashed
            // mid-call, BEFORE running any backend commits. The
            // file's content is fresh on disk; neither graph nor
            // index have seen it yet.
            let mut map = HashMap::new();
            map.insert("a.md".to_string(), PendingOp::Index);
            persist_pending_writes(&workspace.paths.graph_dir, &map).unwrap();
        }

        // Reopen schedules the durable journal replay off the caller.
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        await_recovery_ready(&workspace);
        assert!(!workspace.needs_replay_writes());
        assert!(workspace.pending_writes().is_empty());

        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        let hits = workspace.search(probe, &opts).unwrap();
        assert_eq!(hits.hits.len(), 1);
        assert_eq!(hits.hits[0].path, "a.md");
        assert!(workspace
            .graph()
            .unwrap()
            .files()
            .unwrap()
            .iter()
            .any(|f| f == "a.md"));
    }

    #[test]
    fn pending_writes_replay_degrades_index_op_to_forget_when_file_is_gone() {
        // index_file was journaled before the crash, but between
        // the crash and the replay the user deleted the file from
        // disk. Replay must degrade to forget so the journal entry
        // does not perpetually fail trying to index a missing file.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        {
            let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
            workspace.write_text("ghost.md", "# ghost\nbody\n").unwrap();
            // Index the file so graph + BM25 see it...
            workspace.index_file("ghost.md").unwrap();
            // ...then plant a journal entry as if a follow-up
            // index_file had crashed, and remove the file from
            // disk to simulate "user also deleted it before
            // process restart."
            std::fs::remove_file(workspace_dir.path().join("ghost.md")).unwrap();
            let mut map = HashMap::new();
            map.insert("ghost.md".to_string(), PendingOp::Index);
            persist_pending_writes(&workspace.paths.graph_dir, &map).unwrap();
        }

        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        await_recovery_ready(&workspace);
        assert!(!workspace.needs_replay_writes());

        // After replay the entry should be gone from both backends.
        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert!(workspace.search("ghost", &opts).unwrap().hits.is_empty());
        assert!(!workspace
            .graph()
            .unwrap()
            .files()
            .unwrap()
            .iter()
            .any(|f| f == "ghost.md"));
    }

    #[test]
    fn pending_writes_journal_handles_forget_op() {
        // Symmetric to the index_op replay test: a forget_file
        // call that crashed mid-flight has its journal entry
        // replayed and the backends converge to "no entry."
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        {
            let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
            workspace
                .write_text("doomed.md", "# doomed\nbody\n")
                .unwrap();
            workspace.index_file("doomed.md").unwrap();
            // Simulate: forget_file was about to run but crashed
            // after journaling. File is still on disk; journal
            // says "forget."
            let mut map = HashMap::new();
            map.insert("doomed.md".to_string(), PendingOp::Forget);
            persist_pending_writes(&workspace.paths.graph_dir, &map).unwrap();
        }

        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        await_recovery_ready(&workspace);

        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert!(workspace.search("doomed", &opts).unwrap().hits.is_empty());
        assert!(!workspace
            .graph()
            .unwrap()
            .files()
            .unwrap()
            .iter()
            .any(|f| f == "doomed.md"));
    }

    #[test]
    fn reconcile_repairs_txt_with_stamp_but_no_index_entry() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes.txt", "repairtoken\n").unwrap();
        workspace.reindex(None).unwrap();
        let stamps = workspace.graph().unwrap().files_with_stat().unwrap();
        assert_eq!(stamps.len(), 1);
        assert_eq!(stamps[0].0, "notes.txt");
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            ..SearchOpts::default()
        };
        assert_eq!(
            workspace.search("repairtoken", &opts).unwrap().hits.len(),
            1
        );
        workspace.index().unwrap().forget("notes.txt").unwrap();
        assert!(workspace
            .search("repairtoken", &opts)
            .unwrap()
            .hits
            .is_empty());
        assert_eq!(
            workspace.graph().unwrap().files_with_stat().unwrap(),
            stamps
        );

        let report = workspace.reconcile().unwrap();
        let hits = workspace.search("repairtoken", &opts).unwrap().hits;
        assert_eq!(
            hits.len(),
            1,
            "missing index entry was not repaired: {report:?}"
        );
        assert_eq!(hits[0].path, "notes.txt");
        assert_eq!(report.upserted, ["notes.txt"]);
        assert!(workspace.reconcile().unwrap().upserted.is_empty());
    }

    #[test]
    fn reconcile_is_noop_for_txt_without_chunks() {
        let (_cfg, _root, workspace) = fixture();
        for (rel, text) in [
            ("empty.txt", ""),
            ("whitespace.txt", " \t\r\n\n"),
            ("frontmatter.txt", "---\ntitle: Metadata only\n---\n\n"),
        ] {
            workspace.write_text(rel, text).unwrap();
        }
        workspace.reindex(None).unwrap();
        assert!(workspace.index().unwrap().known_paths().unwrap().is_empty());
        assert_eq!(
            workspace.graph().unwrap().files_with_stat().unwrap().len(),
            3
        );
        for pass in 0..2 {
            arm_derived_state_read_probe(workspace.root().to_path_buf());
            let report = workspace.reconcile().unwrap();
            let reads = take_derived_state_reads(workspace.root());
            assert!(report.upserted.is_empty(), "{report:?}");
            assert!(report.forgotten.is_empty(), "{report:?}");
            assert!(report.failed.is_empty(), "{report:?}");
            assert_eq!(report.unchanged, 3);
            // The rebuild stamps text without settling what the index holds
            // for it, so the first pass may read a stamped file once to learn
            // that its content has no chunks. Later passes must not.
            if pass == 1 {
                assert!(
                    reads.is_empty(),
                    "second pass re-read chunkless text: {reads:?}"
                );
            }
        }
    }

    /// The pass that discovers a `.txt` it cannot decode records it, and the
    /// next pass leaves it alone: no read, no index write, no failure entry.
    /// `warm` runs the discovery after a full rebuild, which is how a cold
    /// open reaches reconcile; otherwise the graph starts empty.
    fn assert_undecodable_txt_is_recorded_once(warm: bool) {
        let (_cfg, root, workspace) = fixture();
        workspace
            .write_text("good.md", "# good\ngoodtoken\n")
            .unwrap();
        std::fs::write(root.path().join("bad.txt"), [0xffu8, 0xfe, 0xfd]).unwrap();
        if warm {
            workspace.reindex(None).unwrap();
        }
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            ..SearchOpts::default()
        };

        arm_derived_state_read_probe(workspace.root().to_path_buf());
        let first = workspace.reconcile().unwrap();
        let first_reads = take_derived_state_reads(workspace.root());
        // Positive control for the instrument: the discovering pass reads
        // the file, so an empty second read list means something.
        assert!(
            first_reads.contains(&"bad.txt".to_string()),
            "{first_reads:?}; {first:?}"
        );
        assert_eq!(first.failed, ["bad.txt"], "{first:?}");
        assert!(workspace
            .index()
            .unwrap()
            .known_paths()
            .unwrap()
            .iter()
            .all(|path| path != "bad.txt"));

        arm_derived_state_read_probe(workspace.root().to_path_buf());
        let second = workspace.reconcile().unwrap();
        let second_reads = take_derived_state_reads(workspace.root());
        assert!(
            !second_reads.contains(&"bad.txt".to_string()),
            "second pass read the undecodable file again: {second_reads:?}; {second:?}"
        );
        assert!(second.failed.is_empty(), "{second:?}");
        assert!(second.upserted.is_empty(), "{second:?}");
        assert_eq!(second.unchanged, 2, "{second:?}");
        assert_eq!(workspace.search("goodtoken", &opts).unwrap().hits.len(), 1);

        // Recorded is not ignored: a rewrite that decodes is picked up. The
        // size differs, so this holds even within the same mtime second.
        std::fs::write(root.path().join("bad.txt"), "rewrittentoken\n").unwrap();
        let third = workspace.reconcile().unwrap();
        assert_eq!(third.upserted, ["bad.txt"], "{third:?}");
        assert_eq!(
            workspace.search("rewrittentoken", &opts).unwrap().hits[0].path,
            "bad.txt"
        );
    }

    #[test]
    fn reconcile_records_an_undecodable_txt_once() {
        assert_undecodable_txt_is_recorded_once(false);
    }

    #[test]
    fn reconcile_records_an_undecodable_txt_once_after_a_rebuild() {
        assert_undecodable_txt_is_recorded_once(true);
    }

    fn assert_reconcile_retains_existing_file_missed_by_walk(rel: &str) {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text(rel, "walkgaptoken\n").unwrap();
        workspace
            .write_text("source.md", &format!("[target]({rel})\n"))
            .unwrap();
        workspace.reindex(None).unwrap();
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            ..SearchOpts::default()
        };
        assert_eq!(
            workspace.search("walkgaptoken", &opts).unwrap().hits.len(),
            1
        );
        assert_eq!(workspace.graph().unwrap().backlinks(rel).unwrap().len(), 1);

        RECONCILE_WALK_SKIP.with(|skip| *skip.borrow_mut() = Some(rel.to_owned()));
        let report = workspace.reconcile().unwrap();
        assert!(root.path().join(rel).is_file());
        let hits = workspace.search("walkgaptoken", &opts).unwrap().hits;
        let backlinks = workspace.graph().unwrap().backlinks(rel).unwrap();
        assert_eq!(
            (hits.len(), backlinks.len()),
            (1, 1),
            "existing file lost derived data: {hits:?}; {backlinks:?}; {report:?}"
        );
        assert_eq!(hits[0].path, rel);
        assert!(report.forgotten.is_empty(), "{report:?}");
        assert!(report.upserted.is_empty(), "{report:?}");
    }

    #[test]
    fn reconcile_retains_existing_txt_missed_by_walk() {
        assert_reconcile_retains_existing_file_missed_by_walk("nested/notes.txt");
    }

    #[test]
    fn reconcile_retains_existing_markdown_missed_by_walk() {
        assert_reconcile_retains_existing_file_missed_by_walk("nested/notes.md");
    }

    #[test]
    fn reconcile_is_noop_for_unchanged_txt() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes.txt", "plain text\n").unwrap();
        workspace.reindex(None).unwrap();
        for _ in 0..2 {
            let report = workspace.reconcile().unwrap();
            assert!(report.upserted.is_empty(), "{report:?}");
            assert!(report.forgotten.is_empty(), "{report:?}");
            assert_eq!(report.unchanged, 1);
        }
        assert!(workspace.graph().unwrap().files().unwrap().is_empty());
    }

    #[test]
    fn reconcile_forgets_txt_removed_offline() {
        let (_cfg, root, workspace) = fixture();
        workspace
            .write_text("notes.txt", "vanishedtoken\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            ..SearchOpts::default()
        };
        assert_eq!(
            workspace.search("vanishedtoken", &opts).unwrap().hits.len(),
            1
        );
        std::fs::remove_file(root.path().join("notes.txt")).unwrap();
        let report = workspace.reconcile().unwrap();
        let hits = workspace.search("vanishedtoken", &opts).unwrap().hits;
        assert!(
            hits.is_empty(),
            "deleted text remains searchable: {hits:?}; {report:?}"
        );
        assert_eq!(report.forgotten, ["notes.txt"]);
    }

    #[test]
    fn reconcile_forgets_txt_orphaned_in_index() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("orphan.txt", "orphantoken\n").unwrap();
        workspace.index_file("orphan.txt").unwrap();
        workspace
            .graph()
            .unwrap()
            .forget_file("orphan.txt")
            .unwrap();
        std::fs::remove_file(root.path().join("orphan.txt")).unwrap();
        let report = workspace.reconcile().unwrap();
        assert!(
            workspace.index().unwrap().known_paths().unwrap().is_empty(),
            "{report:?}"
        );
        assert_eq!(report.forgotten, ["orphan.txt"]);
    }

    #[test]
    fn reconcile_picks_up_modified_txt() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("notes.txt", "oldtoken\n").unwrap();
        workspace.reindex(None).unwrap();
        std::fs::write(
            root.path().join("notes.txt"),
            "replacementtoken with a new size\n",
        )
        .unwrap();
        let report = workspace.reconcile().unwrap();
        assert_eq!(report.upserted, ["notes.txt"]);
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            ..SearchOpts::default()
        };
        assert!(workspace.search("oldtoken", &opts).unwrap().hits.is_empty());
        assert_eq!(
            workspace.search("replacementtoken", &opts).unwrap().hits[0].path,
            "notes.txt"
        );
        assert!(workspace.reconcile().unwrap().upserted.is_empty());
    }

    #[test]
    fn txt_reindex_keeps_inbound_markdown_backlinks() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_text("source.md", "[notes](notes.txt)\n")
            .unwrap();
        workspace.write_text("notes.txt", "plain text\n").unwrap();
        workspace.reindex(None).unwrap();
        let graph = workspace.graph().unwrap();
        assert_eq!(graph.backlinks("notes.txt").unwrap().len(), 1);
        workspace.reconcile().unwrap();
        let after_reconcile = graph.backlinks("notes.txt").unwrap();
        // Restore the source edge so the save check independently observes loss.
        workspace.index_file("source.md").unwrap();
        workspace
            .write_text("notes.txt", "saved plain text\n")
            .unwrap();
        workspace.index_file("notes.txt").unwrap();
        let after_save = graph.backlinks("notes.txt").unwrap();
        assert_eq!(
            (after_reconcile.len(), after_save.len()),
            (1, 1),
            "backlinks after reconcile: {after_reconcile:?}; after save: {after_save:?}"
        );
    }

    /// A note linking to a `.txt` whose bytes do not decode keeps that
    /// backlink across reconcile passes, and the `.txt` keeps its
    /// recorded row: stamped at its stat and marked as putting nothing
    /// in the index.
    #[test]
    fn reconcile_keeps_backlinks_to_an_undecodable_txt() {
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("bad.txt"), [0xffu8, 0xfe, 0xfd]).unwrap();
        workspace
            .write_text("note.md", "# note\n[bad](bad.txt)\n")
            .unwrap();
        let graph = workspace.graph().unwrap();
        for pass in 1..=2 {
            let report = workspace.reconcile().unwrap();
            let backlinks = graph.backlinks("bad.txt").unwrap();
            assert_eq!(
                backlinks.iter().map(|e| e.src.as_str()).collect::<Vec<_>>(),
                ["note.md"],
                "pass {pass}: backlinks to bad.txt: {backlinks:?}; {report:?}"
            );
            assert_eq!(
                graph.paths_without_index_entry().unwrap(),
                ["bad.txt"],
                "pass {pass}: bad.txt has no recorded row; {report:?}"
            );
        }
    }

    #[test]
    fn forget_file_keeps_inbound_markdown_links() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "# a\n[b](b.md)\n").unwrap();
        workspace
            .write_text("b.md", "# b\nforgettoken\n[c](c.md)\n")
            .unwrap();
        workspace.write_text("c.md", "# c\n").unwrap();
        workspace.reindex(None).unwrap();
        let graph = workspace.graph().unwrap();
        assert_eq!(graph.backlinks("b.md").unwrap().len(), 1);
        assert_eq!(graph.neighbors("b.md").unwrap().len(), 1);

        workspace.forget_file("b.md").unwrap();

        let inbound = graph.backlinks("b.md").unwrap();
        assert_eq!(
            inbound.len(),
            1,
            "a.md's link into b.md did not survive the forget: {inbound:?}"
        );
        assert_eq!(inbound[0].src, "a.md");
        let outgoing = graph.neighbors("b.md").unwrap();
        assert!(
            outgoing.is_empty(),
            "b.md's own links survived the forget: {outgoing:?}"
        );
        assert!(graph.backlinks("c.md").unwrap().is_empty());
        assert!(!graph.files().unwrap().contains(&"b.md".to_string()));
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            ..SearchOpts::default()
        };
        assert!(workspace
            .search("forgettoken", &opts)
            .unwrap()
            .hits
            .is_empty());
    }

    #[test]
    fn reconcile_keeps_inbound_links_across_scope_exclusion() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_text("notes/a.md", "# a\n[atticked](../attic/b.md)\n")
            .unwrap();
        workspace
            .write_text("attic/b.md", "# b\nattictoken\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        let graph = workspace.graph().unwrap();
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            ..SearchOpts::default()
        };
        assert_eq!(graph.backlinks("attic/b.md").unwrap().len(), 1);
        assert_eq!(workspace.search("attictoken", &opts).unwrap().hits.len(), 1);

        workspace
            .set_excluded_dirs(vec!["attic".to_string()])
            .unwrap();
        let excluded = workspace.reconcile().unwrap();
        assert_eq!(excluded.forgotten, ["attic/b.md"], "{excluded:?}");
        assert!(workspace
            .search("attictoken", &opts)
            .unwrap()
            .hits
            .is_empty());
        let inbound = graph.backlinks("attic/b.md").unwrap();
        assert_eq!(
            inbound.len(),
            1,
            "excluding attic/ dropped notes/a.md's link into it: {inbound:?}"
        );

        workspace.set_excluded_dirs(vec![]).unwrap();
        let included = workspace.reconcile().unwrap();
        assert_eq!(included.upserted, ["attic/b.md"], "{included:?}");
        assert_eq!(graph.backlinks("attic/b.md").unwrap().len(), 1);
        assert_eq!(workspace.search("attictoken", &opts).unwrap().hits.len(), 1);
    }

    #[test]
    fn reconcile_repairs_markdown_with_node_but_no_index_entry() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_text("notes.md", "# notes\nrepairmdtoken\n")
            .unwrap();
        workspace.index_file("notes.md").unwrap();
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            ..SearchOpts::default()
        };
        assert_eq!(
            workspace.search("repairmdtoken", &opts).unwrap().hits.len(),
            1
        );
        workspace.index().unwrap().forget("notes.md").unwrap();
        assert!(workspace
            .search("repairmdtoken", &opts)
            .unwrap()
            .hits
            .is_empty());
        assert_eq!(workspace.graph().unwrap().files().unwrap(), ["notes.md"]);

        let report = workspace.reconcile().unwrap();
        let hits = workspace.search("repairmdtoken", &opts).unwrap().hits;
        assert_eq!(
            hits.len(),
            1,
            "markdown file with a node and no index entry was not repaired: {report:?}"
        );
        assert_eq!(hits[0].path, "notes.md");
        assert_eq!(report.upserted, ["notes.md"]);

        arm_derived_state_read_probe(workspace.root().to_path_buf());
        let second = workspace.reconcile().unwrap();
        let reads = take_derived_state_reads(workspace.root());
        assert!(second.upserted.is_empty(), "{second:?}");
        assert!(reads.is_empty(), "repaired file read again: {reads:?}");
    }

    #[test]
    fn reconcile_does_not_reread_markdown_without_chunks() {
        let (_cfg, _root, workspace) = fixture();
        for (rel, text) in [
            ("blank.md", "\n\n"),
            ("frontmatter.md", "---\ntitle: Metadata only\n---\n"),
        ] {
            workspace.write_text(rel, text).unwrap();
        }
        workspace.reindex(None).unwrap();
        assert!(workspace.index().unwrap().known_paths().unwrap().is_empty());
        assert_eq!(workspace.graph().unwrap().files().unwrap().len(), 2);
        for pass in 0..2 {
            arm_derived_state_read_probe(workspace.root().to_path_buf());
            let report = workspace.reconcile().unwrap();
            let reads = take_derived_state_reads(workspace.root());
            assert!(report.upserted.is_empty(), "{report:?}");
            assert!(report.forgotten.is_empty(), "{report:?}");
            assert!(report.failed.is_empty(), "{report:?}");
            assert_eq!(report.unchanged, 2);
            // The rebuild writes a document row without settling what the
            // index holds for it, so the first pass may read each file once
            // to learn that its content has no chunks. Later passes must not.
            if pass == 1 {
                assert!(
                    reads.is_empty(),
                    "second pass re-read chunkless markdown: {reads:?}"
                );
            }
        }
    }

    #[test]
    fn reconcile_is_noop_when_disk_matches_graph() {
        // Steady state after a clean reindex: every file on disk
        // has a graph row with matching mtime. Reconcile must
        // touch nothing and report all-unchanged.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.write_text("a.md", "# a\nalpha\n").unwrap();
        workspace.write_text("b.md", "# b\nbeta\n").unwrap();
        workspace.reindex(None).unwrap();

        let report = workspace.reconcile().unwrap();
        assert!(report.upserted.is_empty());
        assert!(report.forgotten.is_empty());
        assert_eq!(report.unchanged, 2);
    }

    #[test]
    fn reconcile_picks_up_files_added_offline() {
        // Simulate "user added files while the watcher was down":
        // the graph snapshot is missing entries that exist on disk.
        // Reconcile must index them and end state must match a
        // fresh reindex.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.write_text("a.md", "# a\nalpha\n").unwrap();
        workspace.reindex(None).unwrap();
        // Add a file directly through write_text (skip index_file
        // to mimic "watcher missed it").
        workspace
            .write_text("c.md", "# c\nreconcile-token gamma\n")
            .unwrap();

        let report = workspace.reconcile().unwrap();
        assert_eq!(report.upserted, vec!["c.md".to_string()]);
        assert!(report.forgotten.is_empty());
        assert_eq!(report.unchanged, 1);

        // End state matches a clean reindex: search hits c.md.
        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        let hits = workspace.search("reconcile-token", &opts).unwrap();
        assert_eq!(hits.hits.len(), 1);
        assert_eq!(hits.hits[0].path, "c.md");
    }

    #[test]
    fn reconcile_forgets_files_removed_offline() {
        // Symmetric to the add case: a file in the graph is gone
        // from disk. Reconcile drops it from both backends.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace
            .write_text("doomed.md", "# doomed\nbye-token\n")
            .unwrap();
        workspace
            .write_text("kept.md", "# kept\nkeep-token\n")
            .unwrap();
        workspace.reindex(None).unwrap();

        // Remove the file directly (mimic watcher miss / external rm).
        std::fs::remove_file(workspace_dir.path().join("doomed.md")).unwrap();

        let report = workspace.reconcile().unwrap();
        assert!(report.upserted.is_empty());
        assert_eq!(report.forgotten, vec!["doomed.md".to_string()]);
        assert_eq!(report.unchanged, 1);

        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert!(workspace
            .search("bye-token", &opts)
            .unwrap()
            .hits
            .is_empty());
        assert!(!workspace
            .graph()
            .unwrap()
            .files()
            .unwrap()
            .iter()
            .any(|f| f == "doomed.md"));
    }

    #[test]
    fn reconcile_skips_an_unreadable_file_and_finishes_the_pass() {
        // A `.md` that is not valid UTF-8 is an ordinary thing to
        // find in an imported note tree, and it must not strand
        // every other file in the walk.
        let (_cfg, root, workspace) = fixture();
        // A graph row whose file is gone. Pass 2 is what forgets it,
        // and pass 2 is what an abort in pass 1 costs, so its
        // presence in the graph afterwards is the deterministic
        // proof the pass stopped early: pass 1 walks a HashMap, so
        // which good files it reaches before the bad one is not.
        workspace
            .write_text("doomed.md", "# doomed\ngone-token\n")
            .unwrap();
        workspace.index_file("doomed.md").unwrap();
        std::fs::remove_file(root.path().join("doomed.md")).unwrap();
        workspace
            .write_text("a-good.md", "# a\nalpha-token\n")
            .unwrap();
        workspace
            .write_text("z-good.md", "# z\nzulu-token\n")
            .unwrap();
        std::fs::write(root.path().join("m-bad.md"), [0xffu8, 0xfe, 0xfd]).unwrap();

        let report = workspace.reconcile().unwrap();

        assert_eq!(
            report.upserted,
            vec!["a-good.md".to_string(), "z-good.md".to_string()]
        );
        assert_eq!(report.failed, vec!["m-bad.md".to_string()]);
        assert_eq!(report.forgotten, vec!["doomed.md".to_string()]);
        assert_eq!(report.unchanged, 0);

        let files = workspace.graph().unwrap().files().unwrap();
        assert!(files.contains(&"a-good.md".to_string()), "{files:?}");
        assert!(files.contains(&"z-good.md".to_string()), "{files:?}");
        assert!(!files.contains(&"doomed.md".to_string()), "{files:?}");
        assert!(!files.contains(&"m-bad.md".to_string()), "{files:?}");

        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert_eq!(
            workspace.search("alpha-token", &opts).unwrap().hits.len(),
            1
        );
        assert_eq!(workspace.search("zulu-token", &opts).unwrap().hits.len(), 1);
        assert!(workspace
            .search("gone-token", &opts)
            .unwrap()
            .hits
            .is_empty());

        // The pass has to converge. A pass left pending re-parks
        // itself, and the chan-server driver re-walks the whole tree
        // with no cooldown while readiness stays `Recovering`.
        let status = workspace.recovery_status();
        assert!(status.active.is_none(), "pass left active: {status:?}");
        assert!(status.pending.is_none(), "pass left pending: {status:?}");
        assert!(status.is_ready(), "workspace not ready: {status:?}");
        assert!(workspace.pending_writes().is_empty());
    }

    #[test]
    fn replay_resolves_an_unreadable_journal_entry() {
        // A journal entry for a file that can never be read would
        // otherwise fail the Replay pass on every open: the pass
        // re-parks itself and the entry is still there next time.
        let (_cfg, root, workspace) = fixture();
        workspace
            .write_text("good.md", "# good\nreplay-token\n")
            .unwrap();
        std::fs::write(root.path().join("bad.md"), [0xffu8, 0xfe, 0xfd]).unwrap();
        // Exactly what a crash between the journal write and the
        // index commit leaves behind.
        {
            let _serial = workspace.write_serial.lock().unwrap();
            workspace
                .journal_record("bad.md", PendingOp::Index)
                .unwrap();
            workspace
                .journal_record("good.md", PendingOp::Index)
                .unwrap();
        }

        let replayed = workspace.replay_pending_writes().unwrap();

        assert_eq!(replayed, 1, "only the readable entry replays");
        assert!(
            workspace.pending_writes().is_empty(),
            "journal still holds {:?}",
            workspace.pending_writes()
        );
        assert!(!workspace.needs_replay_writes());
        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert_eq!(
            workspace.search("replay-token", &opts).unwrap().hits.len(),
            1
        );
        let status = workspace.recovery_status();
        assert!(status.is_ready(), "workspace not ready: {status:?}");
    }

    #[test]
    fn reconcile_picks_up_modified_files() {
        // A file's mtime changed since the last index but the
        // watcher missed the modify event. Reconcile detects the
        // mtime diff and refreshes the indices. Content from the
        // post-modify body must be searchable after.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace
            .write_text("a.md", "# a\noriginal-content-token\n")
            .unwrap();
        workspace.reindex(None).unwrap();

        // Sleep past the 1-second mtime granularity floor of HFS+
        // / older ext4 so the modify is observable via stat. APFS
        // and modern ext4 are nanosecond, but the lowest common
        // denominator drives the test sleep.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(
            workspace_dir.path().join("a.md"),
            "# a\nreplaced-content-token\n",
        )
        .unwrap();

        let report = workspace.reconcile().unwrap();
        assert_eq!(report.upserted, vec!["a.md".to_string()]);
        assert!(report.forgotten.is_empty());

        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert!(workspace
            .search("replaced-content-token", &opts)
            .unwrap()
            .hits
            .iter()
            .any(|h| h.path == "a.md"));
        assert!(workspace
            .search("original-content-token", &opts)
            .unwrap()
            .hits
            .is_empty());
    }

    #[test]
    fn reconcile_catches_same_mtime_different_size_rewrite() {
        // A same-mtime rewrite with different content is caught by the
        // size column. We forcibly stamp the graph's
        // mtime back onto the file after editing so reconcile
        // cannot rely on mtime to spot the change; the size delta
        // is the only signal.
        use std::fs;
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace
            .write_text("twin.md", "# twin\noriginal-token short\n")
            .unwrap();
        workspace.reindex(None).unwrap();

        let file_path = workspace_dir.path().join("twin.md");
        let original_modified = fs::metadata(&file_path).unwrap().modified().unwrap();

        // Rewrite with different length, then stamp the original
        // mtime back. A pure-mtime reconcile would skip this file.
        fs::write(
            &file_path,
            "# twin\nreplaced-token much much longer body to flip the size signal\n",
        )
        .unwrap();
        let f = fs::OpenOptions::new().write(true).open(&file_path).unwrap();
        f.set_modified(original_modified).unwrap();
        drop(f);

        // The mtime restore is load-bearing: without it, this test
        // would pass even with a mtime-only reconcile. Assert it
        // landed (futimens on Unix / SetFileTime on Windows round-
        // trip exactly on every filesystem we target) instead of
        // silently no-opping if it didn't.
        let stamped = fs::metadata(&file_path).unwrap().modified().unwrap();
        assert_eq!(
            stamped, original_modified,
            "File::set_modified must round-trip exactly; without it the size \
             column is unobservable via this test",
        );
        let report = workspace.reconcile().unwrap();
        assert!(
            report.upserted.iter().any(|p| p == "twin.md"),
            "size check should detect content rewrite with restored mtime; got {:?}",
            report,
        );
        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert!(workspace
            .search("replaced-token", &opts)
            .unwrap()
            .hits
            .iter()
            .any(|h| h.path == "twin.md"));
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "recovery-worker begin-probe timing is sensitive to macOS CI scheduling; recovery correctness is covered by the other recovery tests on all platforms"
    )]
    fn nonblocking_open_recovery_reconciles_offline_tree_changes() {
        use std::fs;
        use std::time::{Duration, Instant};

        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let root = workspace_dir.path();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let registered_root = lib.register_workspace(root).unwrap().root_path;

        let workspace = lib.open_workspace(root).unwrap();
        for index in 0..128 {
            fs::write(
                root.join(format!("bulk-{index:03}.md")),
                format!("# bulk {index}\nfixture-token-{index}\n"),
            )
            .unwrap();
        }
        fs::write(root.join("modified.md"), "# modified\nbefore-modify\n").unwrap();
        fs::write(root.join("same-mtime.md"), "# same\nbefore-size\n").unwrap();
        fs::write(root.join("rename-old.md"), "# rename\nrename-token\n").unwrap();
        fs::write(root.join("removed.md"), "# remove\nremove-token\n").unwrap();
        workspace.reindex(None).unwrap();
        workspace.report().unwrap();
        let report_path = workspace.paths().report.clone();
        let report_deadline = Instant::now() + Duration::from_secs(5);
        while !report_path.exists() && Instant::now() < report_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(report_path.exists(), "baseline report was not persisted");

        let same_mtime_path = root.join("same-mtime.md");
        let original_modified = fs::metadata(&same_mtime_path).unwrap().modified().unwrap();
        drop(workspace);

        fs::write(
            root.join("created.md"),
            "# created\ncreated-offline-token\n",
        )
        .unwrap();
        fs::write(
            root.join("modified.md"),
            "# modified\nmodified-offline-token with a changed length\n",
        )
        .unwrap();
        fs::write(
            &same_mtime_path,
            "# same\nsame-mtime-offline-token with a much longer body\n",
        )
        .unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&same_mtime_path)
            .unwrap()
            .set_modified(original_modified)
            .unwrap();
        fs::rename(root.join("rename-old.md"), root.join("rename-new.md")).unwrap();
        fs::remove_file(root.join("removed.md")).unwrap();

        let (probe_tx, probe_rx) = std::sync::mpsc::channel();
        arm_open_recovery_probe(registered_root, probe_tx);
        let caller = std::thread::current().id();
        let reopened = lib.open_workspace(root).unwrap();
        let recovery_thread = probe_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("startup recovery did not begin");
        assert_ne!(
            recovery_thread, caller,
            "Workspace::open walked the populated tree on its caller"
        );

        await_recovery_ready(&reopened);
        reopened.join_open_recovery();

        let graph_files = reopened.graph().unwrap().files().unwrap();
        for expected in [
            "created.md",
            "modified.md",
            "same-mtime.md",
            "rename-new.md",
        ] {
            assert!(
                graph_files.iter().any(|path| path == expected),
                "background recovery missed {expected}: {graph_files:?}"
            );
        }
        for stale in ["rename-old.md", "removed.md"] {
            assert!(
                !graph_files.iter().any(|path| path == stale),
                "background recovery retained {stale}: {graph_files:?}"
            );
        }

        let opts = SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        for token in [
            "created-offline-token",
            "modified-offline-token",
            "same-mtime-offline-token",
            "rename-token",
        ] {
            assert_eq!(
                reopened.search(token, &opts).unwrap().hits.len(),
                1,
                "background recovery did not index {token}"
            );
        }
        assert!(
            reopened
                .search("remove-token", &opts)
                .unwrap()
                .hits
                .is_empty(),
            "background recovery retained removed content"
        );

        let report_paths: Vec<String> = reopened
            .report()
            .unwrap()
            .files
            .into_iter()
            .map(|file| file.path)
            .collect();
        for expected in [
            "created.md",
            "modified.md",
            "same-mtime.md",
            "rename-new.md",
        ] {
            assert!(
                report_paths.iter().any(|path| path == expected),
                "background report recovery missed {expected}: {report_paths:?}"
            );
        }
        for stale in ["rename-old.md", "removed.md"] {
            assert!(
                !report_paths.iter().any(|path| path == stale),
                "background report recovery retained {stale}: {report_paths:?}"
            );
        }
    }

    #[test]
    fn index_file_stamps_pre_read_stat_so_concurrent_writes_stay_visible() {
        // TOCTOU between `stat` and `read_text` inside
        // `index_file_inner`. We use a test-only thread-local hook
        // that fires AFTER stat returns and BEFORE read_text begins
        // to deterministically simulate a concurrent writer landing
        // in that window.
        //
        // Required invariant: the graph row ends up with the
        // POST-write content (because read_text runs after the hook)
        // alongside the PRE-write `(mtime, size)` stamp (because
        // stat ran before the hook). Reconcile, comparing the
        // stamped tuple against the live disk stat, must then see
        // the size delta and trigger a reindex on its next pass.
        //
        // The opposite ordering (read-then-stat) would stamp the
        // POST-write `(mtime, size)` onto the PRE-write content;
        // reconcile would see graph.stat == disk.stat and skip,
        // leaving the drift in place. That regression is exactly
        // what this test pins.
        use std::fs;
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();

        workspace
            .write_text("race.md", "# race\nv1 small\n")
            .unwrap();
        workspace.index_file("race.md").unwrap();

        let pre_stat = workspace.stat("race.md").unwrap();
        let pre_size = pre_stat.size;

        // Arm the one-shot hook: between stat and read inside the
        // next `index_file_inner`, overwrite the file with a body
        // that differs in size so the graph ends up with the
        // pre-write stat + post-write content if the ordering is
        // correct.
        let file_path = workspace_dir.path().join("race.md");
        let new_body = b"# race\nv2 with a noticeably larger payload than v1\n";
        let new_body_len = new_body.len() as u64;
        super::arm_index_file_stat_read_hook(Box::new(move || {
            fs::write(&file_path, new_body).unwrap();
        }));

        workspace.index_file("race.md").unwrap();

        // Post-conditions: the file on disk is the new body, and the
        // graph row carries the pre-write size. The size delta is
        // the load-bearing observable proof of stat-before-read.
        let disk_size = fs::metadata(workspace_dir.path().join("race.md"))
            .unwrap()
            .len();
        assert_eq!(disk_size, new_body_len, "writer hook must have run");
        let graph_rows = workspace.graph().unwrap().files_with_stat().unwrap();
        let (_, _graph_mtime, graph_size) = graph_rows
            .into_iter()
            .find(|(rel, _, _)| rel == "race.md")
            .expect("race.md must have a graph row after index_file");
        assert_eq!(
            graph_size,
            Some(size_to_i64(pre_size)),
            "graph must hold the PRE-write size; got {:?} (pre={pre_size}, post={new_body_len})",
            graph_size,
        );

        // Reconcile must catch the drift (graph size != disk size)
        // and reindex the file on its next pass.
        let report = workspace.reconcile().unwrap();
        assert!(
            report.upserted.iter().any(|p| p == "race.md"),
            "reconcile should detect the stat/content drift; got {:?}",
            report,
        );
    }

    #[test]
    fn reconcile_on_empty_graph_indexes_everything_like_a_fresh_reindex() {
        // Edge case: graph is empty (fresh workspace, or after a
        // reset_workspace). Reconcile sees every disk file as "new"
        // and indexes them all. End state must match what a
        // direct reindex would produce.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.write_text("a.md", "# a\nshared-token\n").unwrap();
        workspace.write_text("b.md", "# b\nshared-token\n").unwrap();
        // Skip the initial reindex so the graph stays empty.

        let report = workspace.reconcile().unwrap();
        assert_eq!(
            report.upserted,
            vec!["a.md".to_string(), "b.md".to_string()]
        );
        assert!(report.forgotten.is_empty());
        assert_eq!(report.unchanged, 0);

        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        let mut hit_paths: Vec<String> = workspace
            .search("shared-token", &opts)
            .unwrap()
            .hits
            .into_iter()
            .map(|h| h.path)
            .collect();
        hit_paths.sort();
        assert_eq!(hit_paths, vec!["a.md".to_string(), "b.md".to_string()]);
    }

    #[test]
    fn open_picks_up_nested_file_added_offline() {
        // Guards the startup path: a markdown file dropped into a nested
        // subdir while no server was watching must be in the graph after the
        // next `open`. Drive the real consumer entry point
        // (`Library::open_workspace` -> `Workspace::open`), not a direct
        // `reconcile()` call, to verify open schedules recovery even when the
        // graph is non-empty.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();

        {
            let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
            workspace
                .write_text("top.md", "# top\nalready-indexed\n")
                .unwrap();
            workspace.reindex(None).unwrap();
            // Sanity: the graph knows about the pre-existing file but
            // not (yet) the nested one we are about to drop offline.
            let files = workspace.graph().unwrap().files().unwrap();
            assert!(files.iter().any(|f| f == "top.md"));
            // Drop the handle so the flock + live-workspace weak ref
            // release; the re-open below then takes the same path a
            // fresh `chan serve` would.
        }

        // Simulate "added while no server watched": write the nested
        // .md straight to disk, bypassing index_file/reconcile. This
        // mirrors `new-team-1/journals/journal-Lead.md` landing while
        // the workspace was offline. Tests may touch the temp tree
        // directly; production user-content writes still route through
        // Workspace.
        let nested_dir = workspace_dir.path().join("new-team-1").join("journals");
        std::fs::create_dir_all(&nested_dir).unwrap();
        std::fs::write(
            nested_dir.join("journal-Lead.md"),
            "# journal\noffline-nested-token\n",
        )
        .unwrap();

        // Re-open via the real startup entry point.
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        await_recovery_ready(&workspace);
        let files = workspace.graph().unwrap().files().unwrap();
        assert!(
            files
                .iter()
                .any(|f| f == "new-team-1/journals/journal-Lead.md"),
            "offline-added nested file missing from graph after open: {files:?}"
        );

        // And it must be searchable, matching a fresh reindex.
        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        let hits = workspace.search("offline-nested-token", &opts).unwrap();
        assert_eq!(hits.hits.len(), 1);
        assert_eq!(hits.hits[0].path, "new-team-1/journals/journal-Lead.md");
    }

    #[test]
    fn reindex_resumes_from_staged_cursor_after_simulated_crash() {
        // Simulate a reindex that crashed mid-parse: pre-stage some
        // of the files via graph.stage_file (bypassing the full
        // reindex), leave the marker, then call reindex. The
        // resume path must skip the already-staged files (no second
        // parse) and the final live graph must include both the
        // pre-staged and the newly-parsed entries.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.write_text("a.md", "# a\n").unwrap();
        workspace.write_text("b.md", "# b\n").unwrap();
        workspace.write_text("c.md", "# c\n").unwrap();
        // Stage a.md and b.md as if a prior reindex got that far
        // and crashed before reaching c.md.
        let graph = workspace.graph().unwrap();
        for rel in ["a.md", "b.md"] {
            let meta = std::fs::metadata(workspace_dir.path().join(rel)).unwrap();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
            let fg = crate::graph::FileGraph {
                rel,
                title: Some("staged-title-must-be-overwritten"),
                mtime,
                size: Some(meta.len() as i64),
                node_kind: crate::graph::NodeKind::File,
                edges: &[],
                headings: &[],
                emails: None,
                aliases: None,
            };
            graph.stage_file(&fg).unwrap();
        }
        assert_eq!(graph.staging_cursor().unwrap().as_deref(), Some("b.md"));

        // Reindex: should skip a.md + b.md (already staged) and
        // parse c.md only. Swap then promotes the staged set.
        workspace.reindex(None).unwrap();
        // Live graph contains all three.
        let mut files = workspace.graph().unwrap().files().unwrap();
        files.sort();
        assert_eq!(files, vec!["a.md", "b.md", "c.md"]);
        // Staging is empty after the swap.
        assert!(workspace
            .graph()
            .unwrap()
            .staging_cursor()
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_rebuild_cut_short_resumes_with_every_file_whatever_the_read_order() {
        // The pass is cancelled after it staged two notes, then run again.
        // The notes are created out of order, so a directory read that
        // hands them in creation order, or in reverse, or by hash, puts a
        // late name first; the resumed pass must still stage every note.
        struct CancelAtSecond(Arc<AtomicBool>);
        impl crate::progress::ProgressCallback for CancelAtSecond {
            fn on_progress(&self, event: crate::progress::ProgressEvent) {
                if event.stage == crate::progress::ProgressStage::GraphRebuild && event.current >= 1
                {
                    self.0.store(true, Ordering::Relaxed);
                }
            }
        }
        let (_cfg, workspace_dir, workspace) = fixture();
        workspace.stop_open_recovery();
        let names = ["m", "c", "x", "a", "q", "f", "z", "k"];
        for name in names {
            std::fs::write(
                workspace_dir.path().join(format!("{name}.md")),
                format!("# {name}\n"),
            )
            .unwrap();
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let cut = workspace.reindex_with(Some(&cancel), &CancelAtSecond(cancel.clone()));
        assert!(matches!(cut, Err(ChanError::Cancelled)), "{cut:?}");
        assert!(
            workspace
                .graph()
                .unwrap()
                .staging_cursor()
                .unwrap()
                .is_some(),
            "the cut pass left its staged notes"
        );

        workspace.reindex(None).unwrap();

        let mut files = workspace.graph().unwrap().files().unwrap();
        files.sort();
        let mut expected: Vec<String> = names.iter().map(|name| format!("{name}.md")).collect();
        expected.sort();
        assert_eq!(files, expected);
    }

    #[test]
    fn reindex_resume_reparses_staged_file_changed_by_checkout() {
        // Checkout-storm hardening: a prior run staged a.md and
        // crashed. Before the next process resumes, the working tree
        // changes a.md in place. Resume must not trust the stale
        // staged row just because its path is <= the cursor; the
        // staging stat tuple no longer matches disk, so the row is
        // purged and parsed again.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace
            .write_text("a.md", "# old\nold-checkout-token\n")
            .unwrap();
        workspace.write_text("b.md", "# b\n").unwrap();

        let graph = workspace.graph().unwrap();
        let fg = crate::graph::FileGraph {
            rel: "a.md",
            title: Some("old"),
            mtime: Some(1),
            size: Some(1),
            node_kind: crate::graph::NodeKind::File,
            edges: &[],
            headings: &[],
            emails: None,
            aliases: None,
        };
        graph.stage_file(&fg).unwrap();
        assert_eq!(graph.staging_cursor().unwrap().as_deref(), Some("a.md"));

        std::fs::write(
            workspace_dir.path().join("a.md"),
            "# new\nnew-checkout-token after checkout\n",
        )
        .unwrap();
        workspace.reindex(None).unwrap();

        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert!(
            workspace
                .search("old-checkout-token", &opts)
                .unwrap()
                .hits
                .is_empty(),
            "stale staged content must not survive resume",
        );
        let hits = workspace.search("new-checkout-token", &opts).unwrap().hits;
        assert_eq!(hits.first().map(|h| h.path.as_str()), Some("a.md"));
    }

    #[test]
    fn reindex_after_simulated_checkout_matches_fresh_full_reindex() {
        // Simulate a checkout by replacing a tracked set of files
        // through atomic renames outside Workspace's write APIs. Once the
        // full rebuild settles, graph + search must match a fresh
        // workspace built directly from the post-checkout tree.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let fresh_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        lib.register_workspace(fresh_dir.path()).unwrap();

        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace
            .write_text("keep.md", "# keep\nshared-token\n")
            .unwrap();
        workspace
            .write_text("swap.md", "# old\nold-token\n")
            .unwrap();
        workspace
            .write_text("delete.md", "# delete\nold-token\n")
            .unwrap();
        workspace.reindex(None).unwrap();

        std::fs::write(
            workspace_dir.path().join("swap.tmp"),
            "# new\ncheckout-token shared-token\n",
        )
        .unwrap();
        std::fs::rename(
            workspace_dir.path().join("swap.tmp"),
            workspace_dir.path().join("swap.md"),
        )
        .unwrap();
        std::fs::remove_file(workspace_dir.path().join("delete.md")).unwrap();
        std::fs::write(
            workspace_dir.path().join("add.md"),
            "# add\ncheckout-token\n",
        )
        .unwrap();
        workspace.reindex(None).unwrap();

        std::fs::write(fresh_dir.path().join("keep.md"), "# keep\nshared-token\n").unwrap();
        std::fs::write(
            fresh_dir.path().join("swap.md"),
            "# new\ncheckout-token shared-token\n",
        )
        .unwrap();
        std::fs::write(fresh_dir.path().join("add.md"), "# add\ncheckout-token\n").unwrap();
        let fresh = lib.open_workspace(fresh_dir.path()).unwrap();
        fresh.reindex(None).unwrap();

        assert_eq!(
            capture_recovery_state(&workspace, "checkout-token"),
            capture_recovery_state(&fresh, "checkout-token"),
        );
    }

    #[test]
    #[ignore = "manual checkout/resume profile; not a CI benchmark"]
    fn checkout_and_resume_profile() {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        for i in 0..80 {
            workspace
                .write_text(
                    &format!("notes/note-{i:03}.md"),
                    &format!("# note {i}\n\nseed-token {i}\n"),
                )
                .unwrap();
        }

        let started = std::time::Instant::now();
        workspace.reindex(None).unwrap();
        let initial = started.elapsed();

        let started = std::time::Instant::now();
        for i in 0..20 {
            let rel = format!("notes/note-{i:03}.md");
            let tmp = workspace_dir.path().join(format!("notes/.swap-{i:03}.md"));
            std::fs::write(&tmp, format!("# note {i}\n\ncheckout-token {i}\n")).unwrap();
            std::fs::rename(tmp, workspace_dir.path().join(&rel)).unwrap();
        }
        workspace.reindex(None).unwrap();
        let checkout = started.elapsed();

        let graph = workspace.graph().unwrap();
        for i in 0..20 {
            let rel = format!("notes/note-{i:03}.md");
            let meta = std::fs::metadata(workspace_dir.path().join(&rel)).unwrap();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
            let fg = crate::graph::FileGraph {
                rel: &rel,
                title: Some("profile-staged"),
                mtime,
                size: Some(meta.len() as i64),
                node_kind: crate::graph::NodeKind::File,
                edges: &[],
                headings: &[],
                emails: None,
                aliases: None,
            };
            graph.stage_file(&fg).unwrap();
        }
        let started = std::time::Instant::now();
        workspace.reindex(None).unwrap();
        let resume = started.elapsed();

        println!(
            "checkout_profile files=80 touched=20 initial_ms={} checkout_settle_ms={} resume_ms={}",
            initial.as_millis(),
            checkout.as_millis(),
            resume.as_millis(),
        );
    }

    #[test]
    fn reindex_sanitizes_staging_when_files_disappear_between_runs() {
        // Pre-stage a file that's no longer on disk; reindex must
        // purge it before the swap so the live graph does not end
        // up with a ghost row pointing at a missing file.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.write_text("alive.md", "# alive\n").unwrap();
        // Stage a row for a file that does not exist on disk.
        let fg = crate::graph::FileGraph {
            rel: "ghost.md",
            title: None,
            mtime: Some(1),
            size: None,
            node_kind: crate::graph::NodeKind::File,
            edges: &[],
            headings: &[],
            emails: None,
            aliases: None,
        };
        workspace.graph().unwrap().stage_file(&fg).unwrap();
        assert_eq!(
            workspace
                .graph()
                .unwrap()
                .staging_cursor()
                .unwrap()
                .as_deref(),
            Some("ghost.md"),
        );

        workspace.reindex(None).unwrap();
        let files = workspace.graph().unwrap().files().unwrap();
        assert!(files.iter().any(|f| f == "alive.md"));
        assert!(
            !files.iter().any(|f| f == "ghost.md"),
            "sanitize must drop staged files not on disk: {files:?}",
        );
    }

    #[test]
    fn write_text_rejects_non_text_extensions() {
        let (_cfg, _root, workspace) = fixture();
        let err = workspace.write_text("img.png", "x").unwrap_err();
        assert!(matches!(err, ChanError::NotEditableText(_)));
    }

    #[test]
    fn read_text_with_stat_returns_content_and_mtime() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "hello").unwrap();
        let (content, stat) = workspace.read_text_with_stat("a.md").unwrap();
        assert_eq!(content, "hello");
        assert_eq!(stat.size, 5);
        assert!(stat.mtime.is_some());
        assert!(stat.mtime_ns.is_some());
        assert!(!stat.is_dir);
    }

    #[test]
    fn read_text_with_stat_bounded_returns_a_file_within_the_bound_whole() {
        let (_cfg, _root, workspace) = fixture();
        let text = "hello \u{e9}\u{20ac}";
        workspace.write_text("a.md", text).unwrap();
        let (_, whole) = workspace.read_text_with_stat("a.md").unwrap();
        for bound in [text.len(), text.len() + 1, 1 << 20] {
            let (content, stat) = workspace
                .read_text_with_stat_bounded("a.md", bound)
                .unwrap();
            assert_eq!(content, text, "bound {bound}");
            assert_eq!(stat, whole, "bound {bound}");
        }
    }

    #[test]
    fn read_text_with_stat_bounded_cuts_at_the_bound_or_the_character_before_it() {
        let (_cfg, root, workspace) = fixture();
        // A three-byte character at bytes 3..6.
        let text = "abc\u{20ac}def";
        std::fs::write(root.path().join("a.md"), text).unwrap();
        for (bound, expected) in [
            (3, "abc"),
            (4, "abc"),
            (5, "abc"),
            (6, "abc\u{20ac}"),
            (7, "abc\u{20ac}d"),
        ] {
            let (content, stat) = workspace
                .read_text_with_stat_bounded("a.md", bound)
                .unwrap();
            assert_eq!(content, expected, "bound {bound}");
            assert_eq!(stat.size, text.len() as u64, "bound {bound}");
        }
        // Bytes past the bound are neither read nor validated.
        std::fs::write(root.path().join("b.md"), [b'a', b'b', b'c', 0xff, 0xfe]).unwrap();
        let (content, stat) = workspace.read_text_with_stat_bounded("b.md", 3).unwrap();
        assert_eq!(content, "abc");
        assert_eq!(stat.size, 5);
    }

    #[test]
    fn read_text_with_stat_bounded_from_reads_one_page_and_checks_its_offset() {
        let (_cfg, _root, workspace) = fixture();
        let text = "abc\u{20ac}def";
        workspace.write_text("a.md", text).unwrap();
        let (page, stat) = workspace
            .read_text_with_stat_bounded_from("a.md", 8, 3)
            .unwrap();
        assert_eq!(page, "\u{20ac}de");
        assert_eq!(stat.size, text.len() as u64);
        for offset in [4, 5] {
            let error = workspace
                .read_text_with_stat_bounded_from("a.md", 8, offset)
                .unwrap_err()
                .to_string();
            assert!(error.contains(&format!("offset {offset}")), "{error}");
            assert!(error.contains("byte 3"), "{error}");
        }
        for offset in [text.len() as u64, text.len() as u64 + 1] {
            let (page, end_stat) = workspace
                .read_text_with_stat_bounded_from("a.md", 8, offset)
                .unwrap();
            assert!(page.is_empty());
            assert_eq!(end_stat.size, text.len() as u64);
        }
    }

    #[test]
    fn bounded_text_offsets_name_the_start_of_multibyte_characters() {
        let (_cfg, _root, workspace) = fixture();
        let text = "a\u{e9}b\u{20ac}c\u{10348}d";
        workspace.write_text("a.md", text).unwrap();
        for (offset, start) in [(2, 1), (5, 4), (9, 8), (10, 8), (11, 8)] {
            let error = workspace
                .read_text_with_stat_bounded_from("a.md", 16, offset)
                .unwrap_err()
                .to_string();
            assert!(error.contains(&format!("offset {offset}")), "{error}");
            assert!(error.contains(&format!("byte {start}")), "{error}");
        }
    }

    #[test]
    fn read_text_with_stat_bounded_refuses_invalid_utf8_it_reads_as_read_text_with_stat_does() {
        let (_cfg, root, workspace) = fixture();
        // An invalid byte inside the bound, and a file whose last character
        // is cut short by its own end rather than by the bound.
        for (name, bytes) in [
            ("bad.md", &[b'a', 0xff, b'b'][..]),
            ("short.md", &[b'a', 0xe2, 0x82][..]),
        ] {
            std::fs::write(root.path().join(name), bytes).unwrap();
            let expected = workspace.read_text_with_stat(name).unwrap_err();
            let err = workspace.read_text_with_stat_bounded(name, 16).unwrap_err();
            assert_eq!(err.to_string(), expected.to_string(), "{name}");
        }
    }

    #[test]
    fn read_text_with_stat_bounded_refuses_a_path_that_is_not_editable_text() {
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("image.bin"), [0, 1, 2, 3]).unwrap();
        assert!(matches!(
            workspace.read_text_with_stat("image.bin").unwrap_err(),
            ChanError::NotEditableText(_)
        ));
        let err = workspace
            .read_text_with_stat_bounded("image.bin", 16)
            .unwrap_err();
        assert!(matches!(err, ChanError::NotEditableText(_)), "{err:?}");
    }

    #[test]
    fn read_text_with_stat_chunked_preserves_utf8_boundaries() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "aé€𐍈z").unwrap();
        let mut saw_meta = false;
        let mut saw_done = false;
        let mut chunks = Vec::new();

        workspace
            .read_text_with_stat_chunked("a.md", 1, |event| {
                match event {
                    TextReadEvent::Meta(stat) => {
                        saw_meta = true;
                        assert_eq!(stat.size, "aé€𐍈z".len() as u64);
                        assert!(stat.mtime_ns.is_some());
                    }
                    TextReadEvent::Chunk(chunk) => chunks.push(chunk.to_string()),
                    TextReadEvent::Done => saw_done = true,
                }
                true
            })
            .unwrap();

        assert!(saw_meta);
        assert!(saw_done);
        assert_eq!(chunks.concat(), "aé€𐍈z");
    }

    #[test]
    fn read_text_with_stat_chunked_rejects_invalid_utf8() {
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("bad.md"), [b'a', 0xff]).unwrap();

        let err = workspace
            .read_text_with_stat_chunked("bad.md", 1, |_| true)
            .unwrap_err();

        assert!(err.to_string().contains("invalid UTF-8"));
    }

    #[test]
    fn read_text_with_stat_chunked_rejects_non_editable_paths() {
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("image.bin"), [0, 1, 2, 3]).unwrap();

        let err = workspace
            .read_text_with_stat_chunked("image.bin", TEXT_READ_CHUNK_SIZE, |_| true)
            .unwrap_err();

        assert!(matches!(err, ChanError::NotEditableText(_)));
    }

    #[cfg(unix)]
    #[test]
    fn read_text_with_stat_chunked_rejects_symlink_target() {
        use std::os::unix::fs::symlink;
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("real.md"), "hi").unwrap();
        symlink("real.md", root.path().join("alias.md")).unwrap();

        let err = workspace
            .read_text_with_stat_chunked("alias.md", TEXT_READ_CHUNK_SIZE, |_| true)
            .unwrap_err();

        assert!(matches!(err, ChanError::SpecialFile { .. }));
    }

    #[test]
    fn read_text_with_stat_chunked_stops_when_callback_returns_false() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "abcdef").unwrap();
        let mut chunks = 0usize;

        workspace
            .read_text_with_stat_chunked("a.md", 1, |event| match event {
                TextReadEvent::Meta(_) => true,
                TextReadEvent::Chunk(_) => {
                    chunks += 1;
                    false
                }
                TextReadEvent::Done => panic!("done should not be emitted after cancellation"),
            })
            .unwrap();

        assert_eq!(chunks, 1);
    }

    #[test]
    fn write_text_if_unchanged_creates_when_missing_with_none() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_text_if_unchanged("a.md", None, None, "v1")
            .unwrap();
        assert_eq!(workspace.read_text("a.md").unwrap(), "v1");
    }

    #[test]
    fn write_text_if_unchanged_conflicts_when_none_but_file_exists() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "v1").unwrap();
        let err = workspace
            .write_text_if_unchanged("a.md", None, None, "v2")
            .unwrap_err();
        assert!(matches!(
            err,
            ChanError::WriteConflict {
                current_mtime_ns: Some(_)
            }
        ));
        assert_eq!(workspace.read_text("a.md").unwrap(), "v1");
    }

    #[test]
    fn write_text_if_unchanged_conflicts_when_expected_but_missing() {
        let (_cfg, _root, workspace) = fixture();
        let err = workspace
            .write_text_if_unchanged("a.md", Some(0), None, "v1")
            .unwrap_err();
        assert!(matches!(
            err,
            ChanError::WriteConflict {
                current_mtime_ns: None
            }
        ));
        assert!(!workspace.exists("a.md"));
    }

    #[test]
    fn write_text_if_unchanged_succeeds_with_matching_mtime() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "v1").unwrap();
        let (_, stat) = workspace.read_text_with_stat("a.md").unwrap();
        workspace
            .write_text_if_unchanged("a.md", stat.mtime_ns, None, "v2")
            .unwrap();
        assert_eq!(workspace.read_text("a.md").unwrap(), "v2");
    }

    #[test]
    fn write_text_if_unchanged_conflicts_with_stale_mtime() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "v1").unwrap();
        let stale = Some(0i64);
        let err = workspace
            .write_text_if_unchanged("a.md", stale, None, "v2")
            .unwrap_err();
        match err {
            ChanError::WriteConflict { current_mtime_ns } => {
                assert!(current_mtime_ns.is_some());
                assert_ne!(current_mtime_ns, stale);
            }
            other => panic!("expected WriteConflict, got {other:?}"),
        }
        assert_eq!(workspace.read_text("a.md").unwrap(), "v1");
    }

    /// Two saves landing within the same wall-clock second must still
    /// produce a conflict when the second writer presents the first
    /// writer's stat token. The sub-second gap is stamped rather than
    /// waited for, because a mount whose mtime does not advance
    /// between two writes is the case this claim is about: racing the
    /// filesystem for one and giving up makes the assertion disappear
    /// on exactly the systems that need it. A mount too coarse to hold
    /// the stamp fails here by name instead of passing silently.
    #[test]
    fn write_text_if_unchanged_detects_subsecond_conflict() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a.md", "v1").unwrap();
        let stale_ns = workspace.stat("a.md").unwrap().mtime_ns;

        workspace.write_text("a.md", "v2").unwrap();
        force_mtime_ns(&root, "a.md", stale_ns.unwrap() + 1);
        assert_ne!(
            workspace.stat("a.md").unwrap().mtime_ns,
            stale_ns,
            "the sub-second gap this test exists for did not stage"
        );

        let err = workspace
            .write_text_if_unchanged("a.md", stale_ns, None, "v3")
            .unwrap_err();
        assert!(matches!(err, ChanError::WriteConflict { .. }));
        assert_eq!(workspace.read_text("a.md").unwrap(), "v2");
    }

    /// Stamp `rel`'s mtime to an exact value, so a test can stage the
    /// collision the CAS has to survive instead of waiting for the
    /// filesystem to produce one.
    fn force_mtime_ns(root: &TempDir, rel: &str, mtime_ns: i64) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(root.path().join(rel))
            .unwrap();
        let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(mtime_ns as u64);
        file.set_times(std::fs::FileTimes::new().set_modified(stamp))
            .unwrap();
    }

    /// The load-bearing case: a filesystem timestamp does not advance
    /// on every write, so an external edit can carry the very token
    /// the caller captured. The mtime test alone reads that as "the
    /// disk is untouched" and overwrites a file nobody looked at.
    #[test]
    fn write_text_if_unchanged_conflicts_when_an_external_edit_kept_the_mtime() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a.md", "baseline").unwrap();
        let token = workspace.stat("a.md").unwrap().mtime_ns;

        workspace.write_text("a.md", "external").unwrap();
        force_mtime_ns(&root, "a.md", token.unwrap());
        assert_eq!(
            workspace.stat("a.md").unwrap().mtime_ns,
            token,
            "the collision this test exists for did not stage"
        );

        let err = workspace
            .write_text_if_unchanged("a.md", token, Some("baseline"), "mine")
            .unwrap_err();
        assert!(matches!(err, ChanError::WriteConflict { .. }));
        assert_eq!(
            workspace.read_text("a.md").unwrap(),
            "external",
            "the external edit must survive"
        );
    }

    /// The same equality, with the disk genuinely untouched, still
    /// writes. Verification must not turn every save into a conflict.
    #[test]
    fn write_text_if_unchanged_writes_when_the_disk_still_holds_the_expected_bytes() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "baseline").unwrap();
        let token = workspace.stat("a.md").unwrap().mtime_ns;
        workspace
            .write_text_if_unchanged("a.md", token, Some("baseline"), "mine")
            .unwrap();
        assert_eq!(workspace.read_text("a.md").unwrap(), "mine");
    }

    /// A caller with no belief about the disk keeps the mtime-only
    /// contract, since it has nothing to be verified against.
    #[test]
    fn write_text_if_unchanged_without_an_expectation_stays_mtime_only() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a.md", "baseline").unwrap();
        let token = workspace.stat("a.md").unwrap().mtime_ns;
        workspace.write_text("a.md", "external").unwrap();
        force_mtime_ns(&root, "a.md", token.unwrap());

        workspace
            .write_text_if_unchanged("a.md", token, None, "mine")
            .unwrap();
        assert_eq!(workspace.read_text("a.md").unwrap(), "mine");
    }

    /// A disk that cannot be read cannot be shown to be safe, so the
    /// write is refused rather than risked.
    #[test]
    fn write_text_if_unchanged_conflicts_when_the_disk_cannot_be_verified() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a.md", "baseline").unwrap();
        let token = workspace.stat("a.md").unwrap().mtime_ns;

        std::fs::write(root.path().join("a.md"), [0xff, 0xfe, 0x00]).unwrap();
        force_mtime_ns(&root, "a.md", token.unwrap());

        let err = workspace
            .write_text_if_unchanged("a.md", token, Some("baseline"), "mine")
            .unwrap_err();
        assert!(matches!(err, ChanError::WriteConflict { .. }));
    }

    #[test]
    fn write_bytes_allows_binary() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_bytes("img.png", &[0xff, 0xd8, 0xff])
            .unwrap();
        assert_eq!(workspace.read("img.png").unwrap(), vec![0xff, 0xd8, 0xff]);
    }

    #[test]
    fn write_bytes_replaces_a_file_open_by_another_handle() {
        use std::io::Read;

        let (_cfg, root, workspace) = fixture();
        workspace.write_bytes("shared.bin", b"old-bytes").unwrap();
        let mut reader = std::fs::File::open(root.path().join("shared.bin")).unwrap();
        workspace.write_bytes("shared.bin", b"new-bytes").unwrap();
        let mut old = Vec::new();
        reader.read_to_end(&mut old).unwrap();
        assert_eq!(old, b"old-bytes", "open reader did not keep the old bytes");
        assert_eq!(
            workspace.read("shared.bin").unwrap(),
            b"new-bytes",
            "fresh open did not see the replacement"
        );
    }

    #[test]
    fn write_bytes_rejects_binary_for_editable_text_path() {
        let (_cfg, _root, workspace) = fixture();

        let err = workspace.write_bytes("note.md", &[0xff, 0xfe]).unwrap_err();

        assert!(matches!(err, ChanError::NonUtf8EditableText(_)), "{err:?}");
        assert!(err
            .to_string()
            .contains("non-UTF-8 bytes to editable text file"));
        assert!(!workspace.exists("note.md"));
    }

    #[test]
    fn write_bytes_treats_legacy_dot_drafts_as_user_content() {
        let (_cfg, root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        std::fs::create_dir_all(root.path().join(".Drafts/untitled-1")).unwrap();
        // The old user directory is ordinary content. A workspace-root
        // write to it cannot touch a new draft in the sidecar.
        workspace
            .write_bytes(".Drafts/untitled-1/pasted.png", &[0x89, b'P', b'N', b'G'])
            .unwrap();

        assert_eq!(
            workspace.read(".Drafts/untitled-1/pasted.png").unwrap(),
            vec![0x89, b'P', b'N', b'G']
        );
        assert!(!workspace
            .drafts_dir()
            .join("untitled-1/pasted.png")
            .exists());
        assert!(root.path().join(".Drafts/untitled-1/pasted.png").is_file());
    }

    #[test]
    fn write_text_rejects_oversize_content_for_new_file() {
        let (_cfg, _root, workspace) = fixture();
        // One byte over the cap. Allocating 2 MiB+1 is fine; the
        // guard rejects before any I/O.
        let big = "x".repeat(TEXT_WRITE_LIMIT as usize + 1);
        let err = workspace.write_text("a.md", &big).unwrap_err();
        match err {
            ChanError::WriteTooLarge { kind, size, limit } => {
                assert_eq!(kind, "text");
                assert_eq!(limit, TEXT_WRITE_LIMIT);
                assert_eq!(size, TEXT_WRITE_LIMIT + 1);
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert!(!workspace.exists("a.md"));
    }

    /// Both sides of the configured ceiling: the last write that fits is
    /// accepted and the first byte past it is refused. Asserting only the
    /// refusal would pass against a ceiling lower than the test believes.
    #[test]
    fn write_bytes_accepts_the_exact_ceiling_and_refuses_one_byte_over() {
        let cap = 4096;
        let (_cfg, _root, workspace) = fixture_with_transfer_cap(cap);

        workspace
            .write_bytes("exact.bin", &vec![0u8; cap as usize])
            .unwrap();
        assert_eq!(workspace.stat("exact.bin").unwrap().size, cap);

        let err = workspace
            .write_bytes("over.bin", &vec![0u8; cap as usize + 1])
            .unwrap_err();
        assert!(matches!(
            err,
            ChanError::WriteTooLarge {
                kind: "bytes",
                size,
                limit,
            } if size == cap + 1 && limit == cap
        ));
        assert!(!workspace.exists("over.bin"));
    }

    /// The ceiling is configuration rather than a constant, which only a
    /// second workspace at a different value can show: each must refuse at its
    /// own boundary and accept what the other refuses.
    #[test]
    fn two_workspaces_enforce_their_own_configured_ceilings() {
        let (_small_cfg, _small_root, small) = fixture_with_transfer_cap(1024);
        let (_large_cfg, _large_root, large) = fixture_with_transfer_cap(8192);

        assert_eq!(small.transfer_max_bytes(), 1024);
        assert_eq!(large.transfer_max_bytes(), 8192);

        let payload = vec![0u8; 4096];
        assert!(matches!(
            small.write_bytes("blob.bin", &payload).unwrap_err(),
            ChanError::WriteTooLarge { limit: 1024, .. }
        ));
        large.write_bytes("blob.bin", &payload).unwrap();
        assert_eq!(large.stat("blob.bin").unwrap().size, 4096);
    }

    /// A pre-cap file (or a binary mistakenly named `.md`) larger
    /// than the configured limit must remain editable: writes up to
    /// its current size go through, only growth beyond it is
    /// rejected. Without this rule, shipping the cap would silently
    /// turn every legacy big file read-only on next save.
    #[test]
    fn write_text_allows_edits_to_legacy_oversize_file() {
        let (_cfg, root, workspace) = fixture();
        // Plant a 3 MiB file directly via std (bypasses the cap).
        let path = root.path().join("legacy.md");
        let big = "y".repeat(TEXT_WRITE_LIMIT as usize + 1024 * 1024);
        std::fs::write(&path, &big).unwrap();
        // Editing the file at the same size succeeds.
        let same_size = "z".repeat(big.len());
        workspace.write_text("legacy.md", &same_size).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len() as usize, big.len());
        // Shrinking succeeds (well within max(prev, limit)).
        workspace.write_text("legacy.md", "shrunk").unwrap();
        assert_eq!(workspace.read_text("legacy.md").unwrap(), "shrunk");
    }

    /// Growing a legacy oversize file past its current size IS
    /// rejected: the effective limit is max(prev_size, configured
    /// limit), so a 3 MiB file caps at 3 MiB on the next write.
    #[test]
    fn write_text_rejects_growth_past_legacy_size() {
        let (_cfg, root, workspace) = fixture();
        let path = root.path().join("legacy.md");
        let prev = "y".repeat(TEXT_WRITE_LIMIT as usize + 1024);
        std::fs::write(&path, &prev).unwrap();
        // One byte over the existing size, well above the configured cap.
        let grown = "z".repeat(prev.len() + 1);
        let err = workspace.write_text("legacy.md", &grown).unwrap_err();
        match err {
            ChanError::WriteTooLarge { limit, size, .. } => {
                assert_eq!(limit, prev.len() as u64, "effective limit = prev size");
                assert_eq!(size, grown.len() as u64);
            }
            other => panic!("unexpected error: {other:?}"),
        }
        // File on disk unchanged.
        assert_eq!(std::fs::metadata(&path).unwrap().len() as usize, prev.len());
    }

    #[test]
    fn list_skips_chan_and_git_at_top_level() {
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join(".chan")).unwrap();
        std::fs::create_dir_all(root.path().join(".git")).unwrap();
        std::fs::write(root.path().join("note.md"), "hi").unwrap();
        let entries = workspace.list("").unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"note.md"));
        assert!(!names.contains(&".chan"));
        assert!(!names.contains(&".git"));
    }

    #[test]
    fn rename_moves_file() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "x").unwrap();
        workspace.rename("a.md", "b/c.md").unwrap();
        assert!(!workspace.exists("a.md"));
        assert!(workspace.exists("b/c.md"));
    }

    // A second open of the same root in THIS process is refused: the writer
    // flock is held by our own pid, so it surfaces `WorkspaceAlreadyOpen` (this
    // chan already has it), not the cross-process `WorkspaceLocked`. The refusal
    // -- no second writer -- is the load-bearing invariant; only the error type
    // distinguishes our own process from a foreign holder (a separate process,
    // a different pid, still yields `WorkspaceLocked`). A fresh `Library` handle
    // has an empty live_workspaces map, so the open reaches the flock rather
    // than the map's pre-check. (`lock::is_contended` maps the Windows
    // LockFileEx error to contention too, so this holds on Windows as on Unix.)
    #[test]
    fn second_open_in_same_process_is_already_open() {
        let (cfg, root, _workspace) = fixture();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let err = lib.open_workspace(root.path()).unwrap_err();
        assert!(matches!(err, ChanError::WorkspaceAlreadyOpen));
    }

    /// Defensive: if the registered workspace path has been replaced by
    /// a symlink (or a regular file) between registration and the
    /// next open, refuse rather than carry on as if it were still a
    /// real directory.
    #[cfg(unix)]
    #[test]
    fn open_refuses_when_root_is_symlink() {
        use std::os::unix::fs::symlink;
        let cfg = TempDir::new().unwrap();
        let real = TempDir::new().unwrap();
        let staging = TempDir::new().unwrap();
        // Register a real directory ...
        let registered_path = staging.path().join("workspace");
        std::fs::create_dir(&registered_path).unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(&registered_path).unwrap();
        // ... then swap it for a symlink to a different directory.
        std::fs::remove_dir(&registered_path).unwrap();
        symlink(real.path(), &registered_path).unwrap();
        let err = lib.open_workspace(&registered_path).unwrap_err();
        assert!(matches!(err, ChanError::SpecialFile { .. }));
    }

    #[test]
    fn open_refuses_when_root_is_regular_file() {
        let cfg = TempDir::new().unwrap();
        let staging = TempDir::new().unwrap();
        let registered_path = staging.path().join("workspace");
        std::fs::create_dir(&registered_path).unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(&registered_path).unwrap();
        // Replace the directory with a regular file.
        std::fs::remove_dir(&registered_path).unwrap();
        std::fs::write(&registered_path, b"not a workspace").unwrap();
        let err = lib.open_workspace(&registered_path).unwrap_err();
        assert!(matches!(err, ChanError::SpecialFile { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn read_text_rejects_symlink_target() {
        use std::os::unix::fs::symlink;
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("real.md"), "hi").unwrap();
        symlink("real.md", root.path().join("alias.md")).unwrap();
        let err = workspace.read_text("alias.md").unwrap_err();
        assert!(matches!(err, ChanError::SpecialFile { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn read_rejects_unix_socket() {
        use std::os::unix::net::UnixListener;
        let (_cfg, root, workspace) = fixture();
        let _l = UnixListener::bind(root.path().join("s")).unwrap();
        let err = workspace.read("s").unwrap_err();
        assert!(matches!(err, ChanError::SpecialFile { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn write_text_refuses_to_clobber_symlink() {
        use std::os::unix::fs::symlink;
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("target.md"), "v1").unwrap();
        symlink("target.md", root.path().join("today.md")).unwrap();
        let err = workspace.write_text("today.md", "v2").unwrap_err();
        assert!(matches!(err, ChanError::SpecialFile { .. }));
        // Both the symlink and its target are intact.
        assert_eq!(
            std::fs::read_to_string(root.path().join("target.md")).unwrap(),
            "v1"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_refuses_through_midpath_symlink_to_outside() {
        use std::os::unix::fs::symlink;
        let outside = TempDir::new().unwrap();
        let (_cfg, root, workspace) = fixture();
        symlink(outside.path(), root.path().join("Backup")).unwrap();
        let err = workspace.write_text("Backup/today.md", "x").unwrap_err();
        assert!(matches!(err, ChanError::SymlinkEscape(_)));
        // The escape path was never written.
        assert!(!outside.path().join("today.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn list_tree_drops_symlinks_and_sockets() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("note.md"), "hi").unwrap();
        symlink("note.md", root.path().join("alias.md")).unwrap();
        let _l = UnixListener::bind(root.path().join("sock")).unwrap();
        let entries = workspace.list_tree().unwrap();
        let paths: Vec<_> = entries.iter().map(|e| e.path.clone()).collect();
        assert!(paths.contains(&"note.md".to_string()));
        assert!(!paths.iter().any(|p| p == "alias.md"));
        assert!(!paths.iter().any(|p| p == "sock"));
    }

    #[cfg(unix)]
    #[test]
    fn list_keeps_symlink_entries_visible() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("note.md"), "hi").unwrap();
        symlink("note.md", root.path().join("alias.md")).unwrap();
        let _l = UnixListener::bind(root.path().join("sock")).unwrap();

        let entries = workspace.list("").unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"note.md"));
        assert!(names.contains(&"alias.md"));
        assert!(!names.contains(&"sock"));
    }

    #[test]
    fn list_tree_prefix_scopes_walk_and_keeps_root_relative_paths() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a.md", "a").unwrap();
        workspace.write_text("notes/deep/b.md", "b").unwrap();
        workspace.write_text("other/c.md", "c").unwrap();
        workspace.write_text("top.md", "t").unwrap();

        let entries = workspace.list_tree_prefix("notes").unwrap();
        let paths: Vec<_> = entries.iter().map(|e| e.path.as_str()).collect();
        // Prefix entry plus everything under it; nothing outside.
        assert!(paths.contains(&"notes"));
        assert!(paths.contains(&"notes/a.md"));
        assert!(paths.contains(&"notes/deep"));
        assert!(paths.contains(&"notes/deep/b.md"));
        assert!(!paths.contains(&"top.md"));
        assert!(!paths.iter().any(|p| p.starts_with("other")));
    }

    #[test]
    fn list_tree_prefix_with_trailing_slash_normalizes() {
        // The list_files tool trims a trailing slash before calling
        // us; verify the workspace method itself accepts both shapes so
        // host-direct callers don't trip on the slash.
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a.md", "a").unwrap();
        let with_slash = workspace.list_tree_prefix("notes/").unwrap();
        let without = workspace.list_tree_prefix("notes").unwrap();
        assert_eq!(
            with_slash.iter().map(|e| &e.path).collect::<Vec<_>>(),
            without.iter().map(|e| &e.path).collect::<Vec<_>>(),
        );
    }

    #[cfg(unix)]
    #[test]
    fn list_tree_prefix_rejects_midpath_symlink_outside_workspace() {
        use std::os::unix::fs::symlink;
        let (_cfg, root, workspace) = fixture();
        let outside = TempDir::new().unwrap();
        std::fs::create_dir_all(outside.path().join("victim")).unwrap();
        std::fs::write(outside.path().join("victim/leak.md"), "secret").unwrap();
        // Create a symlink inside the workspace that points outside it.
        // resolve_safe_strict canonicalizes the deepest existing
        // ancestor and rejects anything that lands above the workspace
        // root, so list_tree_prefix must error rather than walk into
        // the foreign tree.
        symlink(outside.path(), root.path().join("escape")).unwrap();
        let err = workspace.list_tree_prefix("escape/victim").unwrap_err();
        assert!(matches!(err, ChanError::SymlinkEscape(_)), "got {err:?}");
    }

    #[test]
    fn list_tree_prefix_rejects_dotdot() {
        let (_cfg, _root, workspace) = fixture();
        let err = workspace.list_tree_prefix("../escape").unwrap_err();
        assert!(matches!(err, ChanError::PathEscape), "got {err:?}");
    }

    #[test]
    fn list_tree_unified_includes_legacy_dot_drafts_as_user_content() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("notes/intro.md", "# intro\n").unwrap();
        workspace.create_draft_dir("untitled-1").unwrap();
        std::fs::create_dir_all(root.path().join(".Drafts/untitled-1")).unwrap();
        workspace
            .write_text(".Drafts/untitled-1/draft.md", "# draft\n")
            .unwrap();
        workspace
            .write_bytes(".Drafts/untitled-1/pasted.png", &[1, 2, 3])
            .unwrap();

        // The old user directory appears as ordinary content. The new
        // sidecar draft has no workspace-relative tree path.
        let entries = workspace.list_tree_unified().unwrap();
        let paths: Vec<_> = entries.iter().map(|entry| entry.path.as_str()).collect();
        assert!(paths.contains(&"notes/intro.md"));
        assert!(paths.contains(&".Drafts"));
        assert!(paths.contains(&".Drafts/untitled-1"));
        assert!(paths.contains(&".Drafts/untitled-1/draft.md"));
        assert!(paths.contains(&".Drafts/untitled-1/pasted.png"));
        assert!(!paths.iter().any(|path| path.starts_with("Drafts/")));
    }

    #[test]
    fn list_tree_prefix_unified_scopes_legacy_dot_drafts() {
        let (_cfg, root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        workspace.create_draft_dir("untitled-2").unwrap();
        std::fs::create_dir_all(root.path().join(".Drafts/untitled-1")).unwrap();
        std::fs::create_dir_all(root.path().join(".Drafts/untitled-2")).unwrap();
        workspace
            .write_text(".Drafts/untitled-1/draft.md", "# draft\n")
            .unwrap();
        workspace
            .write_text(".Drafts/untitled-2/draft.md", "# other\n")
            .unwrap();

        let entries = workspace
            .list_tree_prefix_unified(".Drafts/untitled-1")
            .unwrap();
        let paths: Vec<_> = entries.iter().map(|entry| entry.path.as_str()).collect();
        assert!(paths.contains(&".Drafts/untitled-1"));
        assert!(paths.contains(&".Drafts/untitled-1/draft.md"));
        assert!(!paths
            .iter()
            .any(|path| path.starts_with(".Drafts/untitled-2")));
    }

    #[cfg(unix)]
    #[test]
    fn remove_rejects_symlink_with_special_file_error() {
        use std::os::unix::fs::symlink;
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("real.md"), "hi").unwrap();
        symlink("real.md", root.path().join("alias.md")).unwrap();
        // Trash refuses to swallow non-regular non-directory entries:
        // restoring a symlink across a cross-fs trash is fragile, and
        // chan-workspace never creates them on its own. Users delete them
        // out-of-band if they really want them gone.
        let err = workspace.remove("alias.md").unwrap_err();
        assert!(matches!(err, ChanError::SpecialFile { .. }));
        // Both the symlink and its target are intact.
        assert!(root.path().join("alias.md").symlink_metadata().is_ok());
        assert!(root.path().join("real.md").exists());
    }

    #[test]
    fn index_file_writes_one_bm25_chunk_per_heading_section() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_text(
                "sections.md",
                "# One\n\nalphaterm body\n\n# Two\n\nbetaterm body\n\n# Three\n\ngammaterm body\n",
            )
            .unwrap();
        workspace.index_file("sections.md").unwrap();
        let opts = SearchOpts::default();
        let mut chunk_ids = Vec::new();
        for term in ["alphaterm", "betaterm", "gammaterm"] {
            let hits = workspace.search(term, &opts).unwrap().hits;
            assert_eq!(
                hits.len(),
                1,
                "{term} must live in exactly one chunk: {hits:?}"
            );
            assert_eq!(hits[0].path, "sections.md");
            chunk_ids.push(hits[0].chunk_id.clone());
        }
        chunk_ids.sort();
        chunk_ids.dedup();
        assert_eq!(
            chunk_ids,
            ["h-0", "h-1", "h-2"],
            "one BM25 chunk per ATX section, none duplicated"
        );
    }

    #[test]
    fn remove_then_restore_round_trips() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a.md", "hello").unwrap();
        workspace.remove("notes/a.md").unwrap();
        assert!(!workspace.exists("notes/a.md"));
        let entries = workspace.trash_list().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].original_path, "notes/a.md");
        workspace.trash_restore(&entries[0].id).unwrap();
        assert_eq!(workspace.read_text("notes/a.md").unwrap(), "hello");
        assert!(workspace.trash_list().unwrap().is_empty());
    }

    #[test]
    fn remove_forgets_the_graph_rows_of_a_non_canonical_spelling() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a.md", "a").unwrap();
        workspace.write_text("b.md", "b").unwrap();
        workspace.reindex(None).unwrap();
        let graph_files = |workspace: &Workspace| {
            let mut files = workspace.graph().unwrap().files().unwrap();
            files.sort();
            files
        };
        assert_eq!(graph_files(&workspace), vec!["b.md", "notes/a.md"]);

        workspace.remove("notes/").unwrap();
        workspace.remove("./b.md").unwrap();

        assert!(
            graph_files(&workspace).is_empty(),
            "{:?}",
            graph_files(&workspace)
        );
        let mut labels: Vec<String> = workspace
            .trash_list()
            .unwrap()
            .into_iter()
            .map(|entry| entry.original_path)
            .collect();
        labels.sort();
        assert_eq!(labels, vec!["b.md", "notes"]);
    }

    #[test]
    fn remove_recursive_directory() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a.md", "a").unwrap();
        workspace.write_text("notes/sub/b.md", "bb").unwrap();
        workspace.remove("notes").unwrap();
        assert!(!workspace.exists("notes/a.md"));
        let entries = workspace.trash_list().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].is_dir);
        workspace.trash_restore(&entries[0].id).unwrap();
        assert_eq!(workspace.read_text("notes/a.md").unwrap(), "a");
        assert_eq!(workspace.read_text("notes/sub/b.md").unwrap(), "bb");
    }

    #[test]
    fn trash_restore_refuses_when_dest_exists() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "v1").unwrap();
        workspace.remove("a.md").unwrap();
        workspace.write_text("a.md", "v2").unwrap();
        let id = workspace.trash_list().unwrap()[0].id.clone();
        let err = workspace.trash_restore(&id).unwrap_err();
        assert!(matches!(err, ChanError::TrashOccupied(_)));
        assert_eq!(workspace.read_text("a.md").unwrap(), "v2");
        assert_eq!(workspace.trash_list().unwrap().len(), 1);
    }

    #[test]
    fn trash_purge_and_empty() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "x").unwrap();
        workspace.write_text("b.md", "y").unwrap();
        workspace.remove("a.md").unwrap();
        workspace.remove("b.md").unwrap();
        let entries = workspace.trash_list().unwrap();
        assert_eq!(entries.len(), 2);
        workspace.trash_purge(&entries[0].id).unwrap();
        assert_eq!(workspace.trash_list().unwrap().len(), 1);
        assert_eq!(
            workspace.trash_empty().unwrap(),
            TrashEmptyReport {
                removed: 1,
                kept_for_recovery: 0
            }
        );
        assert!(workspace.trash_list().unwrap().is_empty());
    }

    #[test]
    fn trash_empty_keeps_an_entry_marked_for_recovery() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("ordinary.md", "x").unwrap();
        workspace.remove("ordinary.md").unwrap();
        // The meta write fails and the undo is blocked, so the trash entry
        // holds the only copy of keep.md and carries the recovery marker.
        workspace.write_text("keep.md", "the only copy").unwrap();
        trash::inject_test_meta_write_failure(
            &workspace.paths.trash,
            Some(&workspace.root().join("keep.md")),
        );
        workspace.remove("keep.md").unwrap_err();
        let marked = trash::recovery_marked_ids(&workspace.paths.trash);
        assert_eq!(marked.len(), 1);
        let payload = workspace.paths.trash.join(&marked[0]).join("payload");

        let report = workspace.trash_empty().unwrap();

        assert_eq!(
            report,
            TrashEmptyReport {
                removed: 1,
                kept_for_recovery: 1
            }
        );
        assert!(workspace.trash_list().unwrap().is_empty());
        assert_eq!(
            std::fs::read_to_string(&payload).ok().as_deref(),
            Some("the only copy"),
            "empty trash destroyed the only remaining copy"
        );

        workspace.trash_purge(&marked[0]).unwrap();
        assert!(!payload.exists());
        assert!(trash::recovery_marked_ids(&workspace.paths.trash).is_empty());
    }

    // ---- drafts ----

    #[test]
    fn workspace_draft_creation_uses_sidecar_without_changing_user_root() {
        let (_cfg, root, workspace) = fixture();
        let user_drafts = root.path().join(".Drafts");
        std::fs::create_dir(&user_drafts).unwrap();
        std::fs::write(user_drafts.join("old.md"), "old user text").unwrap();
        let sidecar_drafts = workspace
            .paths()
            .root
            .canonicalize()
            .unwrap()
            .join("Drafts");

        let created = workspace.create_draft_dir("untitled-1").unwrap();

        assert_eq!(created.abs, sidecar_drafts.join("untitled-1"));
        assert!(created.abs.is_dir());
        assert_eq!(
            std::fs::read_to_string(user_drafts.join("old.md")).unwrap(),
            "old user text"
        );
        assert!(!user_drafts.join("untitled-1").exists());
    }

    #[test]
    fn workspace_draft_reuse_gets_a_new_private_identity() {
        let (_cfg, _root, workspace) = fixture();
        let first = workspace.create_draft_dir("untitled").unwrap();
        let first_id = std::fs::read_to_string(first.abs.join(".chan-draft-id"))
            .expect("a workspace draft must have a durable private identity");
        assert!(!first_id.trim().is_empty());
        std::fs::write(first.abs.join("draft.md"), "# first\n").unwrap();
        let inspection = workspace.inspect_draft("untitled").unwrap();
        assert_eq!(inspection.file_count, 1);
        assert_eq!(inspection.primary_path, "draft.md");
        assert!(!inspection.has_attachments);

        workspace.discard_draft("untitled").unwrap();
        let second = workspace.create_draft_dir("untitled").unwrap();
        let second_id = std::fs::read_to_string(second.abs.join(".chan-draft-id"))
            .expect("a reused name must get its own identity");
        assert_ne!(first_id, second_id);
    }

    #[test]
    fn draft_lifecycle_waits_for_a_pinned_writer_and_retires_the_old_id() {
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("untitled").unwrap();
        let old_id = workspace.draft_id("untitled").unwrap();
        let held = workspace.pin_draft("untitled", &old_id).unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let closing = workspace.clone();
        let closing_id = old_id.clone();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let mut lifecycle = closing
                .begin_draft_lifecycle("untitled", &closing_id)
                .unwrap();
            closing.discard_draft("untitled").unwrap();
            lifecycle.retire();
            done_tx.send(()).unwrap();
        });
        started_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if matches!(
                workspace.pin_draft("untitled", &old_id),
                Err(ChanError::BusyDraft { .. })
            ) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "lifecycle never closed admission"
            );
            std::thread::yield_now();
        }
        assert!(matches!(
            done_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        drop(held);
        done_rx
            .recv_timeout(std::time::Duration::from_secs(15))
            .unwrap();
        worker.join().unwrap();

        workspace.create_draft_dir("untitled").unwrap();
        let new_id = workspace.draft_id("untitled").unwrap();
        assert_ne!(old_id, new_id);
        assert!(workspace.pin_draft("untitled", &old_id).is_err());
        assert!(workspace.pin_draft("untitled", &new_id).is_ok());
    }

    #[test]
    fn workspace_draft_discard_uses_flat_sidecar_trash() {
        let (_cfg, root, workspace) = fixture();
        let created = workspace.create_draft_dir("untitled-1").unwrap();
        std::fs::write(created.abs.join("draft.md"), "unsaved draft").unwrap();

        workspace.discard_draft("untitled-1").unwrap();

        let store = crate::DraftStore::open(&workspace.paths().root).unwrap();
        let entries = store.trash_list().unwrap();
        assert_eq!(
            entries.len(),
            1,
            "discard did not enter the sidecar draft trash"
        );
        assert_eq!(entries[0].original_path, "Drafts/untitled-1");
        assert!(!root.path().join(".Drafts/untitled-1").exists());
        assert!(workspace.trash_list().unwrap().is_empty());
    }

    #[test]
    fn drafts_dir_created_lazily_on_first_draft() {
        let (_cfg, root, workspace) = fixture();
        assert_eq!(
            workspace.drafts_dir(),
            workspace
                .paths()
                .root
                .canonicalize()
                .unwrap()
                .join("Drafts"),
            "drafts dir should be under the metadata-key sidecar"
        );
        assert!(
            !workspace.drafts_dir().exists(),
            "drafts dir should not exist before the first draft"
        );
        assert!(workspace.list_drafts().unwrap().is_empty());

        workspace.create_draft_dir("untitled-1").unwrap();
        assert!(
            workspace.drafts_dir().is_dir(),
            "drafts dir should materialize after the first draft"
        );
        assert!(!root.path().join(".Drafts").exists());
    }

    #[test]
    fn discarded_draft_is_a_restorable_trash_entry() {
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        let store = crate::DraftStore::open(&workspace.paths().root).unwrap();
        store
            .write_primary("untitled-1", "draft.md", "# keep me\n")
            .unwrap();

        workspace.discard_draft("untitled-1").unwrap();

        // A flat entry in the dedicated draft trash, not workspace trash.
        let entries = store.trash_list().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].original_path, "Drafts/untitled-1");
        assert!(entries[0].is_dir);
        assert!(workspace.trash_list().unwrap().is_empty());
        store.trash_restore(&entries[0].id).unwrap();
        assert_eq!(
            std::fs::read_to_string(workspace.drafts_dir().join("untitled-1/draft.md")).unwrap(),
            "# keep me\n"
        );
    }

    #[test]
    fn discarded_draft_survives_reopen_and_nested_legacy_discards_are_hoisted() {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();

        workspace.create_draft_dir("untitled-1").unwrap();
        let store = crate::DraftStore::open(&workspace.paths().root).unwrap();
        store
            .write_primary("untitled-1", "draft.md", "# fresh\n")
            .unwrap();
        workspace.discard_draft("untitled-1").unwrap();

        // Plant an entry in the nested `drafts/` bucket older releases
        // wrote, so the reopen exercises the hoist ahead of its sweep.
        let paths =
            crate::paths::workspace_paths_for_metadata_key_in(cfg.path(), workspace.metadata_key());
        let legacy_src = cfg.path().join("legacy-draft");
        std::fs::create_dir_all(&legacy_src).unwrap();
        std::fs::write(legacy_src.join("draft.md"), b"# legacy\n").unwrap();
        trash::move_into(
            &paths.trash.join("drafts"),
            &legacy_src,
            ".Drafts/untitled-2",
            true,
        )
        .unwrap();

        drop(workspace);
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();

        let labels: Vec<String> = crate::DraftStore::open(&workspace.paths().root)
            .unwrap()
            .trash_list()
            .unwrap()
            .into_iter()
            .map(|e| e.original_path)
            .collect();
        assert_eq!(labels, ["Drafts/untitled-1"]);
        let legacy: Vec<String> = workspace
            .trash_list()
            .unwrap()
            .into_iter()
            .map(|e| e.original_path)
            .collect();
        assert_eq!(legacy, [".Drafts/untitled-2"]);
    }

    #[test]
    fn draft_creation_refuses_missing_workspace_root_without_recreating_it() {
        let (_cfg, _root, workspace) = fixture();
        let root_path = workspace.root().to_path_buf();
        std::fs::remove_dir_all(&root_path).expect("remove harness-owned workspace");
        assert!(!root_path.exists(), "workspace root survived deletion");

        let error = workspace
            .create_draft_dir("untitled-1")
            .expect_err("missing workspace root must reject a new draft");
        assert!(
            matches!(
                error,
                ChanError::WorkspaceRootMissing(ref missing) if missing == &root_path
            ),
            "unexpected draft error: {error}"
        );
        assert!(
            !root_path.exists(),
            "draft creation recreated the deleted workspace root"
        );
    }

    /// A kept recovered draft is proven again by the workspace object that
    /// made it, and is not taken by the next workspace object over the same
    /// sidecar, though it holds the very text.
    #[test]
    fn a_kept_recovered_draft_is_taken_by_the_workspace_object_that_made_it_alone() {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        let text = "# recovered\n";

        let kept = workspace
            .keep_recovered_draft("recovered-notes", "draft.md", text)
            .unwrap();
        let again = workspace
            .keep_recovered_draft("recovered-notes", "draft.md", text)
            .unwrap();

        let crate::RecoveredDraft::Proven { id } = &kept else {
            panic!("{kept:?}");
        };
        assert!(
            matches!(&again, crate::RecoveredDraft::Proven { id: same } if same == id),
            "{again:?}"
        );
        assert_eq!(workspace.draft_id("recovered-notes").unwrap(), *id);
        drop(workspace);
        let reopened = lib.open_workspace(workspace_dir.path()).unwrap();
        let refused = reopened
            .keep_recovered_draft("recovered-notes", "draft.md", text)
            .unwrap_err();
        assert!(
            matches!(refused, ChanError::PathAlreadyExists(ref name) if name == "recovered-notes"),
            "{refused:?}"
        );
        let drafts: Vec<String> = reopened
            .list_drafts()
            .unwrap()
            .into_iter()
            .map(|draft| draft.name)
            .collect();
        assert_eq!(drafts, ["recovered-notes"]);
        assert_eq!(reopened.draft_id("recovered-notes").unwrap(), *id);
    }

    #[test]
    fn text_write_refuses_missing_workspace_root_without_recreating_it() {
        let (_cfg, _root, workspace) = fixture();
        let root_path = workspace.root().to_path_buf();
        std::fs::remove_dir_all(&root_path).expect("remove harness-owned workspace");

        let error = workspace
            .write_text("new.md", "must not land in an orphaned capability")
            .expect_err("missing workspace root must reject a text write");
        assert!(
            matches!(
                error,
                ChanError::WorkspaceRootMissing(ref missing) if missing == &root_path
            ),
            "unexpected write error: {error}"
        );
        assert!(
            !root_path.exists(),
            "text write recreated the deleted workspace root"
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_handle_refuses_a_replacement_at_the_same_root_path() {
        let (_cfg, _root, workspace) = fixture();
        let root_path = workspace.root().to_path_buf();
        std::fs::remove_dir_all(&root_path).expect("remove original workspace root");
        std::fs::create_dir(&root_path).expect("create replacement workspace root");

        let error = workspace
            .write_text("new.md", "must not land in the unlinked original")
            .expect_err("an open handle must reject a replacement root");
        assert!(
            matches!(
                error,
                ChanError::WorkspaceRootMissing(ref missing) if missing == &root_path
            ),
            "unexpected replacement error: {error}"
        );
        assert!(
            !root_path.join("new.md").exists(),
            "write crossed from the original capability into its replacement"
        );
    }

    #[cfg(unix)]
    #[test]
    fn atomic_text_write_reports_root_removed_during_stream() {
        let (_cfg, _root, workspace) = fixture();
        let root_path = workspace.root().to_path_buf();
        workspace.write_text("note.md", "before").unwrap();

        let error = workspace
            .write_atomic_stream("note.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"after")?;
                std::fs::remove_dir_all(&root_path)?;
                Ok(())
            })
            .expect_err("a write racing root deletion must not report success");
        assert!(
            matches!(
                error,
                ChanError::WorkspaceRootMissing(ref missing) if missing == &root_path
            ),
            "unexpected write error: {error}"
        );
        assert!(!root_path.exists(), "workspace root survived deletion");
    }

    #[test]
    fn drafts_create_list_and_promote_roundtrip() {
        // Round-trip: create two drafts, list them,
        // promote one into the workspace root + verify the directory
        // moved + the draft is no longer listed.
        let (_cfg, root, workspace) = fixture();
        let a = workspace.create_draft_dir("untitled-1").unwrap();
        // An arbitrary non-`untitled` draft dir: listing must not
        // assume the Cmd+N prefix.
        let b = workspace.create_draft_dir("scratch-2").unwrap();
        assert!(a.abs.is_dir());
        assert!(b.abs.is_dir());

        // Seed a draft.md plus companion content so promotion treats
        // this as a directory draft.
        std::fs::write(a.abs.join("draft.md"), b"# hello\n").unwrap();
        std::fs::write(a.abs.join("pasted.png"), [1, 2, 3]).unwrap();

        let listed = workspace.list_drafts().unwrap();
        assert_eq!(listed.len(), 2);
        // Sorted by name.
        assert_eq!(listed[0].name, "scratch-2");
        assert_eq!(listed[1].name, "untitled-1");

        // Promote untitled-1 into the workspace root.
        workspace
            .promote_draft("untitled-1", "untitled-1.md")
            .unwrap();
        assert!(root.path().join("untitled-1").is_dir());
        assert!(root.path().join("untitled-1").join("draft.md").is_file());
        assert!(root.path().join("untitled-1").join("pasted.png").is_file());
        assert!(!workspace.drafts_dir().join("untitled-1").exists());

        // scratch-2 still listed; untitled-1 gone.
        let after = workspace.list_drafts().unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].name, "scratch-2");
    }

    #[test]
    fn draft_promotion_uses_chosen_file_stem_for_companions() {
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir(root.path().join("notes")).unwrap();
        let draft = workspace.create_draft_dir("untitled").unwrap();
        std::fs::write(draft.abs.join("draft.md"), "![image](./image.png)\n").unwrap();
        std::fs::write(draft.abs.join("image.png"), [1, 2, 3]).unwrap();

        let report = workspace
            .promote_draft("untitled", "notes/report.md")
            .unwrap();

        assert_eq!(report.target_path, "notes/report");
        assert_eq!(report.primary_path, "notes/report/draft.md");
        assert!(root.path().join("notes/report/draft.md").is_file());
        assert_eq!(
            std::fs::read(root.path().join("notes/report/image.png")).unwrap(),
            [1, 2, 3]
        );
        assert!(!root.path().join("notes/report/.chan-draft-id").exists());
        assert!(!draft.abs.exists());
    }

    #[test]
    fn drawing_with_companion_keeps_its_primary_on_promotion() {
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir(root.path().join("boards")).unwrap();
        let draft = workspace.create_draft_dir("untitled-1").unwrap();
        std::fs::write(draft.abs.join("untitled-1.excalidraw"), "{}\n").unwrap();
        std::fs::write(draft.abs.join("image.png"), [7, 8]).unwrap();

        let report = workspace
            .promote_draft("untitled-1", "boards/sketch.excalidraw")
            .unwrap();

        assert_eq!(report.target_path, "boards/sketch");
        assert_eq!(report.primary_path, "boards/sketch/untitled-1.excalidraw");
        assert!(root
            .path()
            .join("boards/sketch/untitled-1.excalidraw")
            .is_file());
        assert_eq!(
            std::fs::read(root.path().join("boards/sketch/image.png")).unwrap(),
            [7, 8]
        );
        assert!(!draft.abs.exists());
    }

    #[test]
    fn companion_promotion_refuses_an_occupied_chosen_file() {
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir(root.path().join("notes")).unwrap();
        std::fs::write(root.path().join("notes/report.md"), "already here\n").unwrap();
        let draft = workspace.create_draft_dir("untitled").unwrap();
        std::fs::write(draft.abs.join("draft.md"), "![image](./image.png)\n").unwrap();
        std::fs::write(draft.abs.join("image.png"), [1, 2, 3]).unwrap();

        let error = workspace
            .promote_draft("untitled", "notes/report.md")
            .unwrap_err();

        assert!(matches!(error, ChanError::PathAlreadyExists(_)));
        assert_eq!(
            std::fs::read_to_string(root.path().join("notes/report.md")).unwrap(),
            "already here\n"
        );
        assert!(draft.abs.join("draft.md").is_file());
        assert!(!root.path().join("notes/report").exists());
    }

    #[cfg(unix)]
    #[test]
    fn draft_promotion_refuses_a_target_through_an_outbound_symlink() {
        use std::os::unix::fs::symlink;

        let (_cfg, root, workspace) = fixture();
        let outside = TempDir::new().unwrap();
        symlink(outside.path(), root.path().join("outside")).unwrap();
        let draft = workspace.create_draft_dir("untitled").unwrap();
        std::fs::write(draft.abs.join("draft.md"), "# keep me\n").unwrap();

        let error = workspace
            .promote_draft("untitled", "outside/escaped.md")
            .unwrap_err();

        assert!(matches!(error, ChanError::SymlinkEscape(_)));
        assert!(!outside.path().join("escaped.md").exists());
        assert!(draft.abs.join("draft.md").is_file());
    }

    /// Every entry below `dir`, by its `dir`-relative name, sorted.
    #[cfg(unix)]
    fn names_below(dir: &std::path::Path) -> Vec<String> {
        walkdir::WalkDir::new(dir)
            .min_depth(1)
            .sort_by_file_name()
            .into_iter()
            .map(|entry| {
                let entry = entry.unwrap();
                fs_ops::rel_path_text(entry.path().strip_prefix(dir).unwrap())
            })
            .collect()
    }

    /// A draft with a companion, so it promotes as a directory named after
    /// the chosen file's stem.
    #[cfg(unix)]
    fn draft_with_companion(workspace: &Workspace) -> drafts::DraftRef {
        let draft = workspace.create_draft_dir("untitled").unwrap();
        std::fs::write(draft.abs.join("draft.md"), "mine").unwrap();
        std::fs::write(draft.abs.join("image.png"), [1, 2, 3]).unwrap();
        draft
    }

    /// `notes/` is renamed and a symbolic link to a directory outside the
    /// root takes its name after the facade resolved the target and before
    /// the promotion stages anything. The promotion stages in the directory
    /// the facade resolved, so nothing reaches the outside directory, and
    /// the facade's resolution of the parent before anything is placed
    /// leaves the root: the promotion is refused with no publication tried,
    /// and the draft is kept.
    #[cfg(unix)]
    #[test]
    fn draft_promotion_writes_nothing_outside_the_root_when_an_ancestor_becomes_an_outbound_link_before_staging(
    ) {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("notes/sub")).unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::create_dir(outside.path().join("sub")).unwrap();
        let draft = draft_with_companion(&workspace);
        // Drops the hooks no publication reached when the test ends.
        let _hooks = crate::no_replace::hooks::force(crate::no_replace::hooks::Arm::Native);
        let swapped = Rc::new(Cell::new(false));
        drafts::steps::at(drafts::steps::Step::Resolved, {
            let (notes, old) = (root.path().join("notes"), root.path().join("notes-old"));
            let (outside, swapped) = (outside.path().to_path_buf(), Rc::clone(&swapped));
            move || {
                swapped.set(true);
                std::fs::rename(&notes, old)?;
                std::os::unix::fs::symlink(outside, notes)
            }
        });
        let seen = Rc::new(RefCell::new(Vec::new()));
        for point in [
            crate::no_replace::hooks::Point::Publish,
            crate::no_replace::hooks::Point::Promoted,
        ] {
            let (seen, outside) = (Rc::clone(&seen), outside.path().to_path_buf());
            crate::no_replace::hooks::at(point, move || {
                seen.borrow_mut().push(names_below(&outside));
                Ok(())
            });
        }

        let result = workspace.promote_draft("untitled", "notes/sub/report.md");

        assert!(swapped.get(), "the other writer never acted");
        let seen = seen.borrow();
        assert!(
            seen.is_empty(),
            "a publication was tried with the parent replaced, the outside directory holding {seen:?}"
        );
        assert_eq!(names_below(outside.path()), ["sub"]);
        assert!(draft.abs.is_dir(), "the draft was retired");
        assert_eq!(
            names_below(&draft.abs),
            [".chan-draft-id", "draft.md", "image.png"]
        );
        assert!(
            matches!(result, Err(ChanError::WriteConflict { .. })),
            "{result:?}"
        );
        assert_eq!(names_below(&root.path().join("notes-old")), ["sub"]);
    }

    /// `notes/` is moved out of the root after the publication and a
    /// symbolic link to it takes its name: the parent's path still reaches
    /// the directory the promotion worked in, but only by leaving the root.
    /// The facade's last resolution refuses it, what was placed is taken
    /// back, and the draft is kept.
    #[cfg(unix)]
    #[test]
    fn draft_promotion_keeps_the_draft_when_an_ancestor_moves_outside_the_root_behind_a_link_before_its_last_check(
    ) {
        use std::cell::Cell;
        use std::rc::Rc;

        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("notes/sub")).unwrap();
        let outside = TempDir::new().unwrap();
        let draft = draft_with_companion(&workspace);
        let swapped = Rc::new(Cell::new(false));
        crate::no_replace::hooks::at(crate::no_replace::hooks::Point::Promoted, {
            let (notes, moved) = (root.path().join("notes"), outside.path().join("notes"));
            let swapped = Rc::clone(&swapped);
            move || {
                swapped.set(true);
                std::fs::rename(&notes, &moved)?;
                std::os::unix::fs::symlink(moved, notes)
            }
        });

        let result = workspace.promote_draft("untitled", "notes/sub/report.md");

        assert!(swapped.get(), "the other writer never acted");
        assert!(draft.abs.is_dir(), "the draft was retired");
        assert_eq!(
            names_below(&draft.abs),
            [".chan-draft-id", "draft.md", "image.png"]
        );
        assert!(
            matches!(result, Err(ChanError::WriteConflict { .. })),
            "{result:?}"
        );
        assert_eq!(names_below(outside.path()), ["notes", "notes/sub"]);
    }

    /// A target whose parent directory is itself a symbolic link, here a
    /// relative one to a directory inside the root, is refused: the parent
    /// must be a real directory, and nothing reaches the link's target.
    #[cfg(unix)]
    #[test]
    fn draft_promotion_refuses_a_target_whose_parent_is_a_link_inside_the_root() {
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir(root.path().join("real")).unwrap();
        std::os::unix::fs::symlink("real", root.path().join("link")).unwrap();
        let draft = workspace.create_draft_dir("untitled").unwrap();
        std::fs::write(draft.abs.join("draft.md"), "mine").unwrap();

        let result = workspace.promote_draft("untitled", "link/note.md");

        let refusal = format!(
            "target parent {} is not a directory",
            workspace.root().join("link").display()
        );
        assert!(
            matches!(&result, Err(ChanError::Io(message)) if *message == refusal),
            "{result:?}"
        );
        assert_eq!(names_below(&root.path().join("real")), Vec::<String>::new());
        assert!(draft.abs.is_dir(), "the draft was retired");
        assert_eq!(names_below(&draft.abs), [".chan-draft-id", "draft.md"]);
    }

    /// The target's parent `notes/` is renamed away after the publication
    /// and a relative link to it, inside the root, takes its name: the
    /// parent's path reaches the directory the promotion worked in, but
    /// through a link. The last check refuses it, what was placed is taken
    /// back, and the draft is kept.
    #[cfg(unix)]
    #[test]
    fn draft_promotion_keeps_the_draft_when_its_parent_becomes_a_link_inside_the_root_before_its_last_check(
    ) {
        use std::cell::Cell;
        use std::rc::Rc;

        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir(root.path().join("notes")).unwrap();
        let draft = draft_with_companion(&workspace);
        let swapped = Rc::new(Cell::new(false));
        crate::no_replace::hooks::at(crate::no_replace::hooks::Point::Promoted, {
            let (notes, moved) = (root.path().join("notes"), root.path().join("moved"));
            let swapped = Rc::clone(&swapped);
            move || {
                swapped.set(true);
                std::fs::rename(&notes, moved)?;
                std::os::unix::fs::symlink("moved", notes)
            }
        });

        let result = workspace.promote_draft("untitled", "notes/report.md");

        assert!(swapped.get(), "the other writer never acted");
        assert!(draft.abs.is_dir(), "the draft was retired");
        assert_eq!(
            names_below(&draft.abs),
            [".chan-draft-id", "draft.md", "image.png"]
        );
        assert!(
            matches!(result, Err(ChanError::WriteConflict { .. })),
            "{result:?}"
        );
        assert_eq!(
            names_below(&root.path().join("moved")),
            Vec::<String>::new()
        );
    }

    /// Another program renames the workspace root `root` to `moved` and,
    /// with `replace`, makes a new empty directory at the root's path. The
    /// hook raises `swapped` when it runs.
    #[cfg(unix)]
    fn move_root(
        root: &std::path::Path,
        moved: &std::path::Path,
        replace: bool,
        swapped: &std::rc::Rc<std::cell::Cell<bool>>,
    ) -> impl FnOnce() -> std::io::Result<()> {
        let (root, moved) = (root.to_path_buf(), moved.to_path_buf());
        let swapped = std::rc::Rc::clone(swapped);
        move || {
            swapped.set(true);
            std::fs::rename(&root, moved)?;
            if replace {
                std::fs::create_dir(root)?;
            }
            Ok(())
        }
    }

    /// The workspace root is renamed aside and a new empty directory takes
    /// its path after the promotion resolved its target, before anything is
    /// staged or once the promotion published, for a target at the root's
    /// top and a nested one, a single file and a directory. The promotion
    /// works through the root handle it resolved, in the moved tree, and its
    /// last check finds the root's path naming another directory: what was
    /// placed is taken back from the moved tree, nothing reaches the new
    /// directory, the draft is kept, and the answer is the root's loss.
    #[cfg(unix)]
    #[test]
    fn draft_promotion_whose_root_is_replaced_keeps_the_draft_and_answers_the_root_missing() {
        for target in ["report.md", "notes/sub/report.md"] {
            for companion in [false, true] {
                for before_staging in [true, false] {
                    let case =
                        format!("{target}, companion {companion}, before staging {before_staging}");
                    let (_cfg, _root, workspace) = fixture();
                    let root = workspace.root().to_path_buf();
                    std::fs::create_dir_all(root.join("notes/sub")).unwrap();
                    let draft = if companion {
                        draft_with_companion(&workspace)
                    } else {
                        let draft = workspace.create_draft_dir("untitled").unwrap();
                        std::fs::write(draft.abs.join("draft.md"), "mine").unwrap();
                        draft
                    };
                    let kept = names_below(&draft.abs);
                    let before = names_below(&root);
                    let aside = TempDir::new().unwrap();
                    let moved = aside.path().join("moved");
                    let swapped = std::rc::Rc::new(std::cell::Cell::new(false));
                    let swap = move_root(&root, &moved, true, &swapped);
                    if before_staging {
                        drafts::steps::at(drafts::steps::Step::Resolved, swap);
                    } else {
                        crate::no_replace::hooks::at(
                            crate::no_replace::hooks::Point::Promoted,
                            swap,
                        );
                    }

                    let result = workspace.promote_draft("untitled", target);

                    assert!(swapped.get(), "{case}: the other writer never acted");
                    assert!(
                        matches!(&result, Err(ChanError::WorkspaceRootMissing(path)) if *path == root),
                        "{case}: {result:?}"
                    );
                    assert!(draft.abs.is_dir(), "{case}: the draft was retired");
                    assert_eq!(names_below(&draft.abs), kept, "{case}: draft");
                    assert_eq!(
                        std::fs::read_to_string(draft.abs.join("draft.md")).unwrap(),
                        "mine",
                        "{case}: draft text"
                    );
                    assert_eq!(names_below(&moved), before, "{case}: moved root");
                    assert_eq!(names_below(&root), Vec::<String>::new(), "{case}: new root");
                }
            }
        }
    }

    /// The workspace root is moved away once the promotion published, and
    /// nothing takes its path: what was placed is taken back from the moved
    /// tree, the draft is kept, and the answer is the root's loss.
    #[cfg(unix)]
    #[test]
    fn draft_promotion_whose_root_is_moved_away_keeps_the_draft_and_answers_the_root_missing() {
        let (_cfg, _root, workspace) = fixture();
        let root = workspace.root().to_path_buf();
        std::fs::create_dir_all(root.join("notes/sub")).unwrap();
        let draft = draft_with_companion(&workspace);
        let before = names_below(&root);
        let aside = TempDir::new().unwrap();
        let moved = aside.path().join("moved");
        let swapped = std::rc::Rc::new(std::cell::Cell::new(false));
        crate::no_replace::hooks::at(
            crate::no_replace::hooks::Point::Promoted,
            move_root(&root, &moved, false, &swapped),
        );

        let result = workspace.promote_draft("untitled", "notes/sub/report.md");

        assert!(swapped.get(), "the other writer never acted");
        assert!(
            matches!(&result, Err(ChanError::WorkspaceRootMissing(path)) if *path == root),
            "{result:?}"
        );
        assert!(draft.abs.is_dir(), "the draft was retired");
        assert_eq!(
            names_below(&draft.abs),
            [".chan-draft-id", "draft.md", "image.png"]
        );
        assert_eq!(names_below(&moved), before, "moved root");
        assert!(!root.exists(), "something took the root's path");
    }

    #[test]
    fn draft_collision_workspace_is_typed() {
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("occupied").unwrap();
        let error = workspace.create_draft_dir("occupied").unwrap_err();
        assert!(
            matches!(error, ChanError::PathAlreadyExists(ref path) if path == "occupied"),
            "unexpected collision: {error:?}"
        );
    }

    #[test]
    fn rename_into_subtree_is_refused_without_mutation() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a/file.md", "# source\n").unwrap();
        let result = workspace.rename("a", "a/x/y");
        let created_parent = root.path().join("a/x").exists();
        assert!(
            matches!(&result, Err(ChanError::DestinationInsideSource(path)) if path == "a/x/y")
                && !created_parent,
            "result={result:?}; destination parent created inside source={created_parent}"
        );
        assert_eq!(workspace.read_text("a/file.md").unwrap(), "# source\n");
    }

    #[test]
    fn rename_refuses_a_changed_destination_before_the_snapshot_walk() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("dir/a.md", "a").unwrap();
        workspace.write_text("dir/b.md", "b").unwrap();
        let result = workspace.rename_with_link_rewrite_with_limit(
            "dir",
            "moved",
            &crate::progress::NoProgress,
            1,
            Some(RenameDestination::Source { directory: true }),
        );
        assert!(
            matches!(result, Err(ChanError::WriteConflict { .. })),
            "{result:?}"
        );
        assert_eq!(workspace.read_text("dir/a.md").unwrap(), "a");
    }

    #[test]
    fn rename_snapshot_walks_only_the_source_subtree() {
        let (_cfg, root, workspace) = fixture();
        let limit = 4;
        workspace.write_text("small/a.md", "# a\n").unwrap();
        workspace.write_bytes("small/b.bin", b"b").unwrap();
        for n in 0..=limit {
            workspace
                .write_text(&format!("large/{n}.md"), "large\n")
                .unwrap();
        }
        let small = workspace.rename_with_link_rewrite_with_limit(
            "small",
            "moved",
            &crate::progress::NoProgress,
            limit,
            None,
        );
        let oversized = workspace.rename_with_link_rewrite_with_limit(
            "large",
            "oversized",
            &crate::progress::NoProgress,
            limit,
            None,
        );
        assert!(
            matches!(oversized, Err(ChanError::ListingTooLarge { limit: 4, .. })),
            "{oversized:?}"
        );
        assert!(!root.path().join("oversized").exists());
        assert_eq!(
            std::fs::read_dir(root.path().join("large"))
                .unwrap()
                .count(),
            limit + 1
        );
        let outcome = small.expect("a large sibling must not consume the source listing budget");
        assert_eq!(
            outcome.renamed,
            [
                ("small/a.md".to_string(), "moved/a.md".to_string()),
                ("small/b.bin".to_string(), "moved/b.bin".to_string()),
            ]
        );
        assert!(!root.path().join("small").exists());
        assert_eq!(workspace.read_text("moved/a.md").unwrap(), "# a\n");
        assert_eq!(workspace.read("moved/b.bin").unwrap(), b"b");
        assert!(!workspace
            .rename_log
            .lock()
            .unwrap()
            .contains_key("large/0.md"));
    }

    #[cfg(unix)]
    #[test]
    fn rename_snapshot_tracks_a_source_with_a_symlink_component() {
        let (_cfg, root, workspace) = fixture();
        workspace
            .write_text("real/source/file.md", "# source\n")
            .unwrap();
        std::os::unix::fs::symlink("real", root.path().join("alias")).unwrap();
        let outcome = workspace
            .rename_with_link_rewrite("alias/source", "moved")
            .unwrap();
        assert_eq!(
            outcome.renamed,
            [(
                "alias/source/file.md".to_string(),
                "moved/file.md".to_string()
            )]
        );
        assert_eq!(workspace.read_text("moved/file.md").unwrap(), "# source\n");
        assert!(!root.path().join("real/source").exists());
    }

    #[cfg(unix)]
    #[test]
    fn rename_snapshot_refuses_alias_before_listing() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a/sub/file.md", "# source\n").unwrap();
        std::os::unix::fs::symlink("a/sub", root.path().join("link")).unwrap();
        let result = workspace.rename_with_link_rewrite_with_limit(
            "a",
            "link/x/y",
            &crate::progress::NoProgress,
            0,
            None,
        );
        assert!(
            matches!(result, Err(ChanError::DestinationInsideSource(_))),
            "{result:?}"
        );
        assert!(!root.path().join("a/sub/x").exists());
        assert!(workspace.rename_log.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn rename_through_symlink_alias_preserves_rename_log() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a/file.md", "# source\n").unwrap();
        workspace.write_text("old.md", "old\n").unwrap();
        workspace
            .rename_with_link_rewrite("old.md", "new.md")
            .unwrap();
        std::os::unix::fs::symlink("a", root.path().join("link")).unwrap();
        let before = workspace.rename_log.lock().unwrap().clone();
        let persisted = std::fs::read(workspace.paths.graph_dir.join("rename_log.json")).unwrap();
        let result = workspace.rename_with_link_rewrite("a", "link/x/y");
        let stray = root.path().join("a/x").exists();
        assert!(
            matches!(&result, Err(ChanError::DestinationInsideSource(_))) && !stray,
            "rename={result:?}; stray source directory={stray}"
        );
        assert_eq!(*workspace.rename_log.lock().unwrap(), before);
        assert_eq!(
            std::fs::read(workspace.paths.graph_dir.join("rename_log.json")).unwrap(),
            persisted
        );
        assert_eq!(workspace.read_text("a/file.md").unwrap(), "# source\n");
    }

    #[test]
    fn rename_with_link_rewrite_into_subtree_preserves_state() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a/file.md", "# source\n").unwrap();
        workspace
            .write_text("ref.md", "[source](a/file.md)\n")
            .unwrap();
        let log_before = workspace.rename_log.lock().unwrap().clone();
        let result = workspace.rename_with_link_rewrite("a", "a/x/y");
        let created_parent = root.path().join("a/x").exists();
        assert!(
            matches!(&result, Err(ChanError::DestinationInsideSource(path)) if path == "a/x/y")
                && !created_parent,
            "result={result:?}; destination parent created inside source={created_parent}"
        );
        assert_eq!(*workspace.rename_log.lock().unwrap(), log_before);
        assert_eq!(
            workspace.read_text("ref.md").unwrap(),
            "[source](a/file.md)\n"
        );
        assert_eq!(workspace.read_text("a/file.md").unwrap(), "# source\n");
    }

    #[test]
    fn rename_same_path_preserves_directory_and_file() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a/file.md", "# source\n").unwrap();
        workspace.rename("a", "a").unwrap();
        workspace.rename("a/file.md", "a/file.md").unwrap();
        assert_eq!(workspace.read_text("a/file.md").unwrap(), "# source\n");
    }

    #[cfg(unix)]
    #[test]
    fn rename_onto_a_hard_link_does_not_rewrite_or_redirect_links() {
        use std::os::unix::fs::MetadataExt as _;

        let (_cfg, root, workspace) = fixture();
        let text = "[other](other.md)\n";
        workspace.write_text("dir/a.md", text).unwrap();
        let source = root.path().join("dir/a.md");
        let alias = root.path().join("b.md");
        std::fs::hard_link(&source, &alias).unwrap();

        let outcome = workspace
            .rename_with_link_rewrite_checked(
                "dir/a.md",
                "b.md",
                RenameDestination::Source { directory: false },
            )
            .unwrap();

        assert_eq!(workspace.read_text("b.md").unwrap(), text);
        assert_eq!(
            std::fs::metadata(source).unwrap().ino(),
            std::fs::metadata(alias).unwrap().ino()
        );
        assert!(outcome.renamed.is_empty() && outcome.rewritten.is_empty());
        assert!(workspace.rename_log.lock().unwrap().is_empty());
    }

    #[test]
    fn rename_to_the_same_directory_is_a_no_op_before_the_walk() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("dir/a.md", "a").unwrap();
        workspace.write_text("dir/b.md", "b").unwrap();
        let result = workspace.rename_with_link_rewrite_with_limit(
            "dir",
            "./dir",
            &crate::progress::NoProgress,
            1,
            Some(RenameDestination::Source { directory: true }),
        );
        assert!(
            matches!(result, Ok(ref outcome) if outcome.renamed.is_empty()),
            "{result:?}"
        );
        assert!(workspace.rename_log.lock().unwrap().is_empty());
    }

    /// A cancel that never answers yes.
    fn never_cancelled() -> bool {
        false
    }

    /// Everything under `dir`, by its `/`-joined path below it: a file with
    /// its bytes, a symlink with its target, a folder as `None`.
    fn tree_below(dir: &Path) -> std::collections::BTreeMap<String, Option<Vec<u8>>> {
        fn walk(
            dir: &Path,
            below: &str,
            into: &mut std::collections::BTreeMap<String, Option<Vec<u8>>>,
        ) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                let rel = if below.is_empty() {
                    name
                } else {
                    format!("{below}/{name}")
                };
                let file_type = entry.file_type().unwrap();
                if file_type.is_dir() {
                    into.insert(rel.clone(), None);
                    walk(&entry.path(), &rel, into);
                } else if file_type.is_symlink() {
                    let target = std::fs::read_link(entry.path()).unwrap();
                    into.insert(rel, Some(target.into_os_string().into_encoded_bytes()));
                } else {
                    into.insert(rel, Some(std::fs::read(entry.path()).unwrap()));
                }
            }
        }
        let mut found = std::collections::BTreeMap::new();
        walk(dir, "", &mut found);
        found
    }

    /// The rename log in memory, and its persisted body (`None` where it
    /// has none).
    fn rename_log_state(workspace: &Workspace) -> (HashMap<String, String>, Option<Vec<u8>>) {
        let memory = workspace.rename_log.lock().unwrap().clone();
        let disk = match std::fs::read(workspace.paths.graph_dir.join(RENAME_LOG_FILE)) {
            Ok(body) => Some(body),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("rename log unreadable: {error}"),
        };
        (memory, disk)
    }

    /// Give `workspace` a rename log with one pair in it, in memory and on
    /// disk, by a one-call rename of a file of its own.
    fn seed_rename_log(workspace: &Workspace) {
        workspace.write_text("seed-old.md", "seed\n").unwrap();
        workspace
            .rename_with_link_rewrite("seed-old.md", "seed-new.md")
            .unwrap();
        let (memory, disk) = rename_log_state(workspace);
        assert!(!memory.is_empty() && disk.is_some());
    }

    /// Make each of `folders` and write each of `files` under `root`.
    fn plant(root: &Path, folders: &[&str], files: &[(&str, &[u8])]) {
        for folder in folders {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        for (path, bytes) in files {
            std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            std::fs::write(root.join(path), bytes).unwrap();
        }
    }

    /// Whether `result` is the write conflict with no time of a plan whose
    /// source or destination folder is no longer what it recorded.
    fn plan_changed<T>(result: &Result<T>) -> bool {
        matches!(
            result,
            Err(ChanError::WriteConflict {
                current_mtime_ns: None
            })
        )
    }

    /// A plan of a file, of a folder tree, of the same tree spelled with a
    /// leading `./` and a trailing `/`, and of an empty folder records the
    /// pairs the one-call rename of the same tree answers, the spellings the
    /// rename log keeps, the entries its walk kept and none unread, and
    /// changes nothing: the tree's names and bytes, the rename log in memory
    /// and on disk. On Unix a symlink in the tree is neither an entry nor a
    /// pair, in the plan and in the one-call rename alike.
    #[test]
    fn a_rename_plan_records_what_the_one_call_rename_moves_and_changes_nothing() {
        let folders: &[&str] = &["dest", "empty", "src/sub/empty", "src/.git/objects"];
        let files: &[(&str, &[u8])] = &[
            ("note.md", b"# note\n"),
            ("src/a.md", b"# a\n"),
            ("src/b.bin", b"\x00\x01"),
            ("src/sub/c.md", b"# c\n"),
            ("src/sub/deeper/d.txt", b"d\n"),
            ("src/.git/config", b"[core]\n"),
            ("src/.git/objects/x", b"x"),
            ("src/.chan-write-stale", b"half"),
        ];
        assert!(crate::fs_ops::is_atomic_write_temp_name(
            ".chan-write-stale"
        ));
        // The walk keeps the folder, its four files and its three folders,
        // and leaves out the control folder, the write temporary and, on
        // Unix, the symlink.
        for (from, to, entries, spelled) in [
            ("note.md", "dest/note.md", 1, ("note.md", "dest/note.md")),
            ("src", "dest/src", 8, ("src", "dest/src")),
            ("./src/", "dest/src/", 8, ("src", "dest/src")),
            ("empty", "dest/empty", 1, ("empty", "dest/empty")),
        ] {
            let (_cfg, root, workspace) = fixture();
            let (_twin_cfg, twin_root, twin) = fixture();
            for root in [root.path(), twin_root.path()] {
                plant(root, folders, files);
                #[cfg(unix)]
                std::os::unix::fs::symlink("a.md", root.join("src/link.md")).unwrap();
            }
            seed_rename_log(&workspace);
            let tree = tree_below(root.path());
            let log = rename_log_state(&workspace);

            let plan = workspace
                .plan_rename(from, to, Some(RenameDestination::Absent), &never_cancelled)
                .unwrap();

            assert_eq!(tree_below(root.path()), tree, "{from}");
            assert_eq!(rename_log_state(&workspace), log, "{from}");
            let outcome = twin.rename_with_link_rewrite(from, to).unwrap();
            assert_eq!(plan.renamed(), outcome.renamed.as_slice(), "{from}");
            assert!(
                !plan
                    .renamed()
                    .iter()
                    .any(|(old, _)| old.ends_with("link.md")),
                "{from}: {:?}",
                plan.renamed()
            );
            assert_eq!(plan.entry_count(), entries, "{from}");
            assert_eq!(plan.unread(), 0, "{from}");
            assert_eq!((plan.from_path(), plan.to_path()), spelled);
            assert_eq!(plan.destination_class(), RenameDestination::Absent);
            assert_eq!(plan.is_folder(), from != "note.md", "{from}");
            assert!(!plan.is_noop());
        }
    }

    /// A refused plan answers as the preflight answers, and changes nothing.
    #[test]
    fn a_refused_rename_plan_answers_as_the_preflight_and_changes_nothing() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &[],
            &[("a/file.md", b"# a\n"), ("other.md", b"other\n")],
        );
        #[cfg(unix)]
        std::os::unix::fs::symlink("other.md", root.path().join("link.md")).unwrap();
        seed_rename_log(&workspace);
        let tree = tree_below(root.path());
        let log = rename_log_state(&workspace);
        let plan = |from, to, expected| workspace.plan_rename(from, to, expected, &never_cancelled);

        let inside = plan("a", "a/x/y", None);
        assert!(
            matches!(&inside, Err(ChanError::DestinationInsideSource(path)) if path == "a/x/y"),
            "{inside:?}"
        );
        let occupied = plan("a/file.md", "other.md", None);
        assert!(
            matches!(&occupied, Err(ChanError::PathAlreadyExists(path)) if path == "other.md"),
            "{occupied:?}"
        );
        let class = plan(
            "a/file.md",
            "free.md",
            Some(RenameDestination::Source { directory: false }),
        );
        assert!(plan_changed(&class), "{class:?}");
        let missing = plan("nope.md", "free.md", None);
        assert!(
            matches!(missing, Err(ChanError::NotFound(_))),
            "{missing:?}"
        );
        #[cfg(unix)]
        {
            let special = plan("link.md", "free.md", None);
            assert!(
                matches!(special, Err(ChanError::SpecialFile { .. })),
                "{special:?}"
            );
        }

        assert_eq!(tree_below(root.path()), tree);
        assert_eq!(rename_log_state(&workspace), log);
    }

    /// A plan whose destination folder is missing, by one level or by two,
    /// is `NotFound` naming that folder, and makes no folder on the way.
    #[test]
    fn a_rename_plan_into_a_missing_folder_is_not_found_and_makes_nothing() {
        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &[], &[("a.md", b"# a\n")]);
        let tree = tree_below(root.path());
        for (to, folder) in [("one/a.md", "one"), ("one/two/a.md", "one/two")] {
            let plan = workspace.plan_rename("a.md", to, None, &never_cancelled);
            assert!(
                matches!(&plan, Err(ChanError::NotFound(message)) if *message == format!("not found: {folder}")),
                "{to}: {plan:?}"
            );
        }
        assert!(!root.path().join("one").exists());
        assert_eq!(tree_below(root.path()), tree);
    }

    /// The plan's walk is bounded by the source's own entries (a larger
    /// sibling tree does not count), a source one entry over the bound is
    /// `ListingTooLarge` naming it, a cancel that says yes is `Cancelled`
    /// through the public entry, and neither changes anything.
    #[test]
    fn a_rename_plan_is_bounded_by_its_source_and_cancelled_and_changes_nothing() {
        let (_cfg, root, workspace) = fixture();
        let limit = 4;
        let mut files: Vec<(String, &[u8])> = Vec::new();
        for n in 0..limit - 1 {
            files.push((format!("small/{n}.md"), b"small\n"));
        }
        for n in 0..limit {
            files.push((format!("over/{n}.md"), b"over\n"));
        }
        for n in 0..4 * limit {
            files.push((format!("big/{n}.md"), b"big\n"));
        }
        let files: Vec<(&str, &[u8])> = files.iter().map(|(p, b)| (p.as_str(), *b)).collect();
        plant(root.path(), &[], &files);
        let tree = tree_below(root.path());

        let small = workspace
            .plan_rename_with_limit("small", "moved", None, &never_cancelled, limit)
            .unwrap();
        assert_eq!(small.entry_count(), limit);
        let over = workspace.plan_rename_with_limit("over", "moved", None, &never_cancelled, limit);
        assert!(
            matches!(over, Err(ChanError::ListingTooLarge { limit: 4, .. })),
            "{over:?}"
        );
        let asked = std::cell::Cell::new(0);
        let cancelled = workspace.plan_rename("small", "moved", None, &|| {
            asked.set(asked.get() + 1);
            true
        });
        assert!(
            matches!(cancelled, Err(ChanError::Cancelled)),
            "{cancelled:?}"
        );
        assert_eq!(asked.get(), 1);
        assert_eq!(tree_below(root.path()), tree);
    }

    /// With every entry of one subfolder failing, as a walk error or as
    /// metadata that cannot be read, the plan counts each of them unread and
    /// holds every other pair and none of theirs; with no fault it counts
    /// none. What it cannot read is kept out of its bound: under a walk
    /// error a bound of the entries it can read plans; an entry whose
    /// metadata fails meets the bound before its metadata is read, so under
    /// that fault the largest bound every walked entry would pass if unread
    /// entries counted (one under them all) plans.
    #[test]
    fn a_rename_plan_counts_the_entries_its_walk_cannot_read() {
        use crate::list_entry_faults::{fail, Fault};

        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &[],
            &[
                ("src/a.md", b"a"),
                ("src/keep/b.md", b"b"),
                ("src/bad/c.md", b"c"),
                ("src/bad/d.md", b"d"),
                ("src/bad/e.md", b"e"),
            ],
        );
        let pair = |name: &str| (format!("src/{name}"), format!("moved/{name}"));
        let plan = || {
            workspace
                .plan_rename("src", "moved", None, &never_cancelled)
                .unwrap()
        };

        let whole = plan();
        assert_eq!(whole.unread(), 0);
        assert_eq!(
            whole.renamed(),
            ["a.md", "bad/c.md", "bad/d.md", "bad/e.md", "keep/b.md"].map(pair)
        );
        // Five entries read (the folder, a.md, keep, keep/b.md, bad) and
        // three that are not.
        for (fault, bound) in [(Fault::Entry, 5), (Fault::Type, 7)] {
            let _fault = fail(&workspace.root().join("src/bad"), fault);
            let partial = plan();
            assert_eq!(partial.unread(), 3, "{fault:?}");
            assert_eq!(
                partial.renamed(),
                ["a.md", "keep/b.md"].map(pair),
                "{fault:?}"
            );
            let bounded =
                workspace.plan_rename_with_limit("src", "moved", None, &never_cancelled, bound);
            assert!(
                matches!(&bounded, Ok(plan) if plan.unread() == 3 && plan.entry_count() == 5),
                "{fault:?}: {bounded:?}"
            );
        }
    }

    /// A subfolder the process cannot list leaves the plan's walk one error,
    /// which the plan counts unread; it holds no pair under that subfolder
    /// and every other pair.
    #[cfg(unix)]
    #[test]
    fn a_rename_plan_counts_a_subfolder_its_walk_cannot_list() {
        use super::look_tests::ModeGuard;
        use std::os::unix::fs::PermissionsExt as _;

        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &[],
            &[
                ("src/a.md", b"a"),
                ("src/keep/b.md", b"b"),
                ("src/locked/c.md", b"c"),
                ("src/locked/d.md", b"d"),
            ],
        );
        let locked = root.path().join("src/locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let guard = ModeGuard(locked.clone(), 0o755);
        if std::fs::read_dir(&locked).is_ok() {
            eprintln!("SKIPPED: this process lists a 0o000 directory");
            return;
        }

        let plan = workspace.plan_rename("src", "moved", None, &never_cancelled);
        drop(guard);

        eprintln!("plan={plan:?}");
        let plan = plan.unwrap();
        assert_eq!(plan.unread(), 1);
        assert_eq!(plan.entry_count(), 5);
        assert_eq!(
            plan.renamed(),
            ["a.md", "keep/b.md"].map(|name| (format!("src/{name}"), format!("moved/{name}")))
        );
    }

    /// One plan of a folder builds one walk, from the source; a same-path
    /// plan builds none, is a no-op and moves nothing.
    #[test]
    fn one_rename_plan_builds_one_walk_from_its_source_and_a_same_path_plan_none() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &[],
            &[("src/a.md", b"a"), ("src/sub/b.md", b"b")],
        );
        await_recovery_ready(&workspace);
        let walks = || listing_limit_test_hooks::walks_built(&workspace);

        let before = walks();
        workspace
            .plan_rename("src", "moved", None, &never_cancelled)
            .unwrap();
        let mut expected = before.clone();
        *expected.entry("src".to_string()).or_default() += 1;
        assert_eq!(walks(), expected);

        let before = walks();
        let same = workspace
            .plan_rename("src", "./src/", None, &never_cancelled)
            .unwrap();
        assert_eq!(walks(), before);
        assert!(same.is_noop());
        assert!(same.renamed().is_empty());
        assert_eq!(same.entry_count(), 0);
        assert_eq!(same.unread(), 0);
        assert_eq!(
            same.destination_class(),
            RenameDestination::Source { directory: true }
        );
    }

    /// A planned file and a planned folder are renamed: the source name is
    /// gone, the destination holds the same bytes (on Unix the same inode),
    /// and the rename log and the walks built are what they were.
    #[test]
    fn a_planned_rename_moves_the_entry_and_leaves_the_rename_log_and_the_walks_alone() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &["dest"],
            &[
                ("a.md", b"# a\n"),
                ("tree/b.md", b"# b\n"),
                ("tree/sub/c.bin", b"c"),
            ],
        );
        seed_rename_log(&workspace);
        await_recovery_ready(&workspace);
        let contents = |path: &Path| {
            if path.is_dir() {
                (None, tree_below(path))
            } else {
                (Some(std::fs::read(path).unwrap()), Default::default())
            }
        };
        for (from, to) in [("a.md", "dest/a.md"), ("tree", "dest/tree")] {
            let before = contents(&root.path().join(from));
            #[cfg(unix)]
            let inode = {
                use std::os::unix::fs::MetadataExt as _;
                std::fs::symlink_metadata(root.path().join(from))
                    .unwrap()
                    .ino()
            };
            let plan = workspace
                .plan_rename(from, to, Some(RenameDestination::Absent), &never_cancelled)
                .unwrap();
            let log = rename_log_state(&workspace);
            let walks = listing_limit_test_hooks::walks_built(&workspace);

            let renamed = workspace.rename_planned(&plan);

            assert!(matches!(renamed, Ok(true)), "{from}: {renamed:?}");
            assert!(!root.path().join(from).exists(), "{from}");
            assert_eq!(contents(&root.path().join(to)), before, "{from}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                let moved = std::fs::symlink_metadata(root.path().join(to)).unwrap();
                assert_eq!(moved.ino(), inode, "{from}");
            }
            assert_eq!(rename_log_state(&workspace), log, "{from}");
            assert_eq!(listing_limit_test_hooks::walks_built(&workspace), walks);
        }
    }

    /// A destination folder removed after the plan is `NotFound` naming it,
    /// and the planned rename makes it no more than it moves the source.
    #[test]
    fn a_planned_rename_into_a_folder_removed_after_the_plan_is_not_found_and_makes_nothing() {
        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &["dest"], &[("a.md", b"# a\n")]);
        let plan = workspace
            .plan_rename("a.md", "dest/a.md", None, &never_cancelled)
            .unwrap();
        std::fs::remove_dir(root.path().join("dest")).unwrap();

        let renamed = workspace.rename_planned(&plan);

        assert!(
            matches!(&renamed, Err(ChanError::NotFound(message)) if message == "not found: dest"),
            "{renamed:?}"
        );
        assert_eq!(std::fs::read(root.path().join("a.md")).unwrap(), b"# a\n");
        assert!(!root.path().join("dest").exists());
    }

    /// A destination folder replaced after the plan (renamed aside, another
    /// made at its path) is the write conflict with no time; the source
    /// stays and neither folder gets an entry.
    #[test]
    fn a_planned_rename_into_a_folder_replaced_after_the_plan_is_a_conflict() {
        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &["dest"], &[("a.md", b"# a\n")]);
        let plan = workspace
            .plan_rename("a.md", "dest/a.md", None, &never_cancelled)
            .unwrap();
        std::fs::rename(root.path().join("dest"), root.path().join("aside")).unwrap();
        std::fs::create_dir(root.path().join("dest")).unwrap();

        let renamed = workspace.rename_planned(&plan);

        assert!(plan_changed(&renamed), "{renamed:?}");
        assert_eq!(std::fs::read(root.path().join("a.md")).unwrap(), b"# a\n");
        assert!(tree_below(&root.path().join("dest")).is_empty());
        assert!(tree_below(&root.path().join("aside")).is_empty());
    }

    /// A source that changed after the plan is the write conflict with no
    /// time, both names as they were: a file written to another length; a
    /// file written at its length with its modification time set back; a
    /// file replaced by another renamed over it; a folder renamed aside with
    /// another made at its path; a file removed with a folder made at its
    /// path.
    #[test]
    fn a_planned_rename_of_a_source_changed_after_the_plan_is_a_conflict() {
        let (_cfg, root, workspace) = fixture();
        let at = |rel: &str| root.path().join(rel);
        let cases: [(&str, &str, &dyn Fn()); 5] = [
            ("written.md", "w.md", &|| {
                std::fs::write(at("written.md"), "longer than it was\n").unwrap()
            }),
            ("touched.md", "t.md", &|| {
                std::fs::write(at("touched.md"), "# y\n").unwrap();
                let file = std::fs::File::options()
                    .write(true)
                    .open(at("touched.md"))
                    .unwrap();
                let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800);
                file.set_modified(old).unwrap();
            }),
            ("replaced.md", "r.md", &|| {
                std::fs::write(at("beside.md"), "# x\n").unwrap();
                std::fs::rename(at("beside.md"), at("replaced.md")).unwrap();
            }),
            ("folder", "f", &|| {
                std::fs::rename(at("folder"), at("folder-aside")).unwrap();
                std::fs::create_dir(at("folder")).unwrap();
            }),
            ("gone.md", "g.md", &|| {
                std::fs::remove_file(at("gone.md")).unwrap();
                std::fs::create_dir(at("gone.md")).unwrap();
            }),
        ];
        plant(
            root.path(),
            &[],
            &[
                ("written.md", b"# x\n"),
                ("touched.md", b"# x\n"),
                ("replaced.md", b"# x\n"),
                ("folder/a.md", b"# x\n"),
                ("gone.md", b"# x\n"),
            ],
        );
        for (from, to, change) in cases {
            let plan = workspace
                .plan_rename(from, to, None, &never_cancelled)
                .unwrap();
            change();
            let tree = tree_below(root.path());

            let renamed = workspace.rename_planned(&plan);

            assert!(plan_changed(&renamed), "{from}: {renamed:?}");
            assert_eq!(tree_below(root.path()), tree, "{from}");
            assert!(!at(to).exists(), "{from}");
        }
    }

    /// A destination that changed after the plan moves nothing: a file made
    /// at a free destination is kept and the planned rename is
    /// `PathAlreadyExists(to)`; on Unix, a plan onto a hard link of the
    /// source requires that class at the rename, so the link removed after
    /// the plan is the write conflict with no time and nothing is at the
    /// destination. The source stays in place.
    #[test]
    fn a_planned_rename_onto_a_destination_changed_after_the_plan_moves_nothing() {
        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &[], &[("a.md", b"mine")]);
        let plan = workspace
            .plan_rename("a.md", "b.md", None, &never_cancelled)
            .unwrap();
        std::fs::write(root.path().join("b.md"), "theirs").unwrap();

        let renamed = workspace.rename_planned(&plan);

        assert!(
            matches!(&renamed, Err(ChanError::PathAlreadyExists(path)) if path == "b.md"),
            "{renamed:?}"
        );
        assert_eq!(std::fs::read(root.path().join("b.md")).unwrap(), b"theirs");
        assert_eq!(std::fs::read(root.path().join("a.md")).unwrap(), b"mine");

        #[cfg(unix)]
        {
            std::fs::hard_link(root.path().join("a.md"), root.path().join("c.md")).unwrap();
            let plan = workspace
                .plan_rename("a.md", "c.md", None, &never_cancelled)
                .unwrap();
            assert_eq!(
                plan.destination_class(),
                RenameDestination::Source { directory: false }
            );
            std::fs::remove_file(root.path().join("c.md")).unwrap();

            let renamed = workspace.rename_planned(&plan);

            assert!(plan_changed(&renamed), "{renamed:?}");
            assert_eq!(std::fs::read(root.path().join("a.md")).unwrap(), b"mine");
            assert!(!root.path().join("c.md").exists());
        }
    }

    /// A same-path plan answers false and changes nothing, before its
    /// source is compared, so a file written since its plan answers false
    /// too; on Unix a plan onto a hard link of the source holds the pair of
    /// the two names and answers false with both names one inode; a plan to
    /// a spelling that differs only in case renames, the folder listing the
    /// new spelling and the bytes kept.
    #[test]
    fn planned_renames_onto_the_source_itself_or_another_case_answer_as_the_rename() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &[],
            &[("same.md", b"same"), ("Note.md", b"note")],
        );
        let plan = |from, to| {
            workspace
                .plan_rename(from, to, None, &never_cancelled)
                .unwrap()
        };

        let tree = tree_below(root.path());
        let same = workspace.rename_planned(&plan("same.md", "same.md"));
        assert!(matches!(same, Ok(false)), "{same:?}");
        assert_eq!(tree_below(root.path()), tree);

        let unwritten = plan("same.md", "same.md");
        std::fs::write(root.path().join("same.md"), "same, written\n").unwrap();
        let written = workspace.rename_planned(&unwritten);
        assert!(matches!(written, Ok(false)), "{written:?}");
        assert_eq!(
            std::fs::read(root.path().join("same.md")).unwrap(),
            b"same, written\n"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            std::fs::hard_link(root.path().join("same.md"), root.path().join("link.md")).unwrap();
            let link_plan = plan("same.md", "link.md");
            assert_eq!(
                link_plan.renamed(),
                [("same.md".to_string(), "link.md".to_string())]
            );
            let linked = workspace.rename_planned(&link_plan);
            assert!(matches!(linked, Ok(false)), "{linked:?}");
            let ino = |rel: &str| std::fs::metadata(root.path().join(rel)).unwrap().ino();
            assert_eq!(ino("same.md"), ino("link.md"));
        }

        let case = workspace.rename_planned(&plan("Note.md", "note.md"));
        assert!(matches!(case, Ok(true)), "{case:?}");
        let names: Vec<String> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().any(|name| name == "note.md")
                && !names.iter().any(|name| name == "Note.md"),
            "{names:?}"
        );
        assert_eq!(std::fs::read(root.path().join("note.md")).unwrap(), b"note");
    }

    /// A plan is an owned value a thread can send and share, and a plan made
    /// on one thread is renamed on another.
    #[test]
    fn a_rename_plan_made_on_one_thread_renames_on_another() {
        fn sendable<T: Send + Sync + 'static>() {}
        sendable::<RenamePlan>();

        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &["dest"], &[("a.md", b"# a\n")]);
        let plan = std::thread::spawn({
            let workspace = Arc::clone(&workspace);
            move || workspace.plan_rename("a.md", "dest/a.md", None, &never_cancelled)
        })
        .join()
        .unwrap()
        .unwrap();
        let renamed = std::thread::spawn({
            let workspace = Arc::clone(&workspace);
            move || workspace.rename_planned(&plan)
        })
        .join()
        .unwrap();

        assert!(matches!(renamed, Ok(true)), "{renamed:?}");
        assert_eq!(
            std::fs::read(root.path().join("dest/a.md")).unwrap(),
            b"# a\n"
        );
    }

    /// A plan into a folder that exists and is read-only, of a file and of
    /// a folder, is refused with the text the one-call rename answers for
    /// the same two paths, and nothing is made or changed in either
    /// workspace; a destination whose folder is missing under a read-only
    /// folder is `NotFound` naming the missing folder.
    #[cfg(unix)]
    #[test]
    fn a_rename_plan_refuses_a_read_only_destination_folder_as_the_rename_does() {
        use super::look_tests::ModeGuard;
        use std::os::unix::fs::PermissionsExt as _;

        let (_cfg, root, workspace) = fixture();
        let (_twin_cfg, twin_root, twin) = fixture();
        let mut guards = Vec::new();
        for root in [root.path(), twin_root.path()] {
            plant(
                root,
                &["ro"],
                &[("a.md", b"# a\n"), ("tree/b.md", b"# b\n")],
            );
            std::fs::set_permissions(root.join("ro"), std::fs::Permissions::from_mode(0o555))
                .unwrap();
            guards.push(ModeGuard(root.join("ro"), 0o755));
        }
        seed_rename_log(&workspace);
        seed_rename_log(&twin);
        let trees = (tree_below(root.path()), tree_below(twin_root.path()));
        let logs = (rename_log_state(&workspace), rename_log_state(&twin));

        let mut answers = Vec::new();
        for (from, to) in [("a.md", "ro/a.md"), ("tree", "ro/tree")] {
            let plan = workspace.plan_rename(from, to, None, &never_cancelled);
            let renamed = twin.rename(from, to);
            answers.push((from, plan.map(|_| ()), renamed));
        }
        let missing = workspace.plan_rename("a.md", "ro/missing/a.md", None, &never_cancelled);
        let after = (tree_below(root.path()), tree_below(twin_root.path()));
        drop(guards);

        for (from, plan, renamed) in answers {
            eprintln!("{from}: plan={plan:?}; rename={renamed:?}");
            let text = "destination directory is read-only: ro";
            assert!(
                matches!(&plan, Err(ChanError::Io(message)) if message == text),
                "{from}: {plan:?}"
            );
            assert_eq!(format!("{plan:?}"), format!("{renamed:?}"), "{from}");
        }
        assert!(
            matches!(&missing, Err(ChanError::NotFound(message)) if message == "not found: ro/missing"),
            "{missing:?}"
        );
        assert_eq!(after, trees);
        assert_eq!(
            (rename_log_state(&workspace), rename_log_state(&twin)),
            logs
        );
    }

    /// A plan of a read-only file onto a hard link of itself is refused
    /// with the text the one-call rename answers, both names still one
    /// inode with their bytes and their mode. Inside a read-only folder the
    /// name's refusal comes first, as in the one-call rename.
    #[cfg(unix)]
    #[test]
    fn a_rename_plan_refuses_a_read_only_file_at_a_hard_link_as_the_rename_does() {
        use super::look_tests::ModeGuard;
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let (_cfg, root, workspace) = fixture();
        let (_twin_cfg, twin_root, twin) = fixture();
        let mut guards = Vec::new();
        for root in [root.path(), twin_root.path()] {
            plant(root, &[], &[("a.md", b"# a\n"), ("ro/a.md", b"# a\n")]);
            for (file, link) in [("a.md", "b.md"), ("ro/a.md", "ro/b.md")] {
                std::fs::set_permissions(root.join(file), std::fs::Permissions::from_mode(0o444))
                    .unwrap();
                std::fs::hard_link(root.join(file), root.join(link)).unwrap();
            }
            std::fs::set_permissions(root.join("ro"), std::fs::Permissions::from_mode(0o555))
                .unwrap();
            guards.push(ModeGuard(root.join("ro"), 0o755));
        }

        let plan = workspace.plan_rename("a.md", "b.md", None, &never_cancelled);
        let renamed = twin.rename("a.md", "b.md");
        let inside = workspace.plan_rename("ro/a.md", "ro/b.md", None, &never_cancelled);
        let inside_renamed = twin.rename("ro/a.md", "ro/b.md");
        drop(guards);

        eprintln!("plan={plan:?}; rename={renamed:?}");
        eprintln!("inside: plan={inside:?}; rename={inside_renamed:?}");
        assert!(
            matches!(&inside, Err(ChanError::Io(message)) if message == "path is read-only: ro/b.md"),
            "{inside:?}"
        );
        assert_eq!(
            format!("{:?}", inside.map(|_| ())),
            format!("{inside_renamed:?}")
        );
        assert!(
            matches!(&plan, Err(ChanError::Io(message)) if message == "path is read-only: b.md"),
            "{plan:?}"
        );
        assert_eq!(format!("{:?}", plan.map(|_| ())), format!("{renamed:?}"));
        for root in [root.path(), twin_root.path()] {
            let (a, b) = (
                std::fs::metadata(root.join("a.md")).unwrap(),
                std::fs::metadata(root.join("b.md")).unwrap(),
            );
            assert_eq!(a.ino(), b.ino());
            assert_eq!(a.permissions().mode() & 0o777, 0o444);
            assert_eq!(std::fs::read(root.join("b.md")).unwrap(), b"# a\n");
        }
    }

    /// Where the one-call rename runs no write preflight, the plan takes
    /// neither read-only look: a read-only file in a read-only folder
    /// planned onto its own path, and a folder planned onto itself through
    /// a symlink to its read-only parent, are planned and renamed as no-ops,
    /// as the one-call rename of the same two paths is.
    #[cfg(unix)]
    #[test]
    fn a_rename_plan_takes_no_read_only_look_where_the_rename_runs_no_write_preflight() {
        use super::look_tests::ModeGuard;
        use std::os::unix::fs::PermissionsExt as _;

        let (_cfg, root, workspace) = fixture();
        let (_twin_cfg, twin_root, twin) = fixture();
        let mut guards = Vec::new();
        for root in [root.path(), twin_root.path()] {
            plant(
                root,
                &[],
                &[("ro/a.md", b"# a\n"), ("a/sub/b.md", b"# b\n")],
            );
            std::os::unix::fs::symlink("a", root.join("link")).unwrap();
            std::fs::set_permissions(root.join("ro/a.md"), std::fs::Permissions::from_mode(0o444))
                .unwrap();
            for folder in ["ro", "a"] {
                std::fs::set_permissions(root.join(folder), std::fs::Permissions::from_mode(0o555))
                    .unwrap();
                guards.push(ModeGuard(root.join(folder), 0o755));
            }
        }
        let tree = tree_below(root.path());

        let same = workspace.plan_rename("ro/a.md", "ro/a.md", None, &never_cancelled);
        let same_renamed = same
            .as_ref()
            .ok()
            .map(|plan| workspace.rename_planned(plan));
        let same_twin = twin.rename("ro/a.md", "ro/a.md");
        let alias = workspace.plan_rename("a/sub", "link/sub", None, &never_cancelled);
        let alias_renamed = alias
            .as_ref()
            .ok()
            .map(|plan| workspace.rename_planned(plan));
        let alias_twin = twin.rename("a/sub", "link/sub");
        let after = (tree_below(root.path()), tree_below(twin_root.path()));
        drop(guards);

        eprintln!("same: plan={same:?}; renamed={same_renamed:?}; twin={same_twin:?}");
        eprintln!("alias: plan={alias:?}; renamed={alias_renamed:?}; twin={alias_twin:?}");
        let same = same.unwrap();
        assert!(same.is_noop());
        assert!(matches!(same_renamed, Some(Ok(false))), "{same_renamed:?}");
        assert!(same_twin.is_ok(), "{same_twin:?}");
        let alias = alias.unwrap();
        assert_eq!(
            alias.destination_class(),
            RenameDestination::Source { directory: true }
        );
        assert!(
            matches!(alias_renamed, Some(Ok(false))),
            "{alias_renamed:?}"
        );
        assert!(alias_twin.is_ok(), "{alias_twin:?}");
        assert_eq!(after, (tree.clone(), tree));
    }

    /// The plan makes no probe in the destination's folder: the folder's
    /// modification time, set back, is where it was set after the plan,
    /// while the write preflight of the same destination moves it.
    #[cfg(unix)]
    #[test]
    fn a_rename_plan_makes_no_probe_in_the_destination_folder() {
        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &["dest"], &[("a.md", b"# a\n")]);
        let folder = std::fs::File::open(root.path().join("dest")).unwrap();
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800);
        folder.set_modified(old).unwrap();
        let modified = || folder.metadata().unwrap().modified().unwrap();

        workspace
            .plan_rename("a.md", "dest/a.md", None, &never_cancelled)
            .unwrap();
        assert_eq!(modified(), old);

        workspace.fs.ensure_writable("dest/a.md").unwrap();
        assert_ne!(modified(), old);
    }

    /// The planned rename looks at no mode again. A plan onto a hard link
    /// of the source, the file made read-only after it, is a no-op with both
    /// names one inode. A plan into a writable folder made read-only after
    /// it answers what the system answers to the rename: where the mode
    /// stops this process, the permission error of the rename, with the
    /// source in place and nothing in the folder.
    #[cfg(unix)]
    #[test]
    fn a_planned_rename_after_a_mode_change_answers_what_the_rename_meets() {
        use super::look_tests::ModeGuard;
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &["dest", "probe"],
            &[("a.md", b"# a\n"), ("src/x.md", b"# x\n")],
        );
        std::fs::hard_link(root.path().join("a.md"), root.path().join("b.md")).unwrap();
        let linked = workspace
            .plan_rename("a.md", "b.md", None, &never_cancelled)
            .unwrap();
        std::fs::set_permissions(
            root.path().join("a.md"),
            std::fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        let renamed = workspace.rename_planned(&linked);
        assert!(matches!(renamed, Ok(false)), "{renamed:?}");
        let ino = |rel: &str| std::fs::metadata(root.path().join(rel)).unwrap().ino();
        assert_eq!(ino("a.md"), ino("b.md"));

        let plan = workspace
            .plan_rename("src/x.md", "dest/x.md", None, &never_cancelled)
            .unwrap();
        let mut guards = Vec::new();
        for folder in ["dest", "probe"] {
            std::fs::set_permissions(
                root.path().join(folder),
                std::fs::Permissions::from_mode(0o555),
            )
            .unwrap();
            guards.push(ModeGuard(root.path().join(folder), 0o755));
        }
        if std::fs::write(root.path().join("probe/write.md"), "x").is_ok() {
            eprintln!("SKIPPED: this process writes into a 0o555 directory");
            return;
        }
        let renamed = workspace.rename_planned(&plan);
        let dest = tree_below(&root.path().join("dest"));
        drop(guards);

        eprintln!("renamed={renamed:?}");
        assert!(
            matches!(&renamed, Err(ChanError::Io(message))
                if message == "Permission denied (os error 13)"),
            "{renamed:?}"
        );
        assert_eq!(
            std::fs::read(root.path().join("src/x.md")).unwrap(),
            b"# x\n"
        );
        assert!(dest.is_empty(), "{dest:?}");
    }

    /// The rename of `from` to `to` planned, renamed and recorded, the rename
    /// answering true: the plan, and the link rewrite the record answers.
    fn record_rename(workspace: &Workspace, from: &str, to: &str) -> (RenamePlan, RewritePlan) {
        let plan = workspace
            .plan_rename(from, to, None, &never_cancelled)
            .unwrap();
        assert!(workspace.rename_planned(&plan).unwrap(), "{from} -> {to}");
        let rewrite = workspace.record_renames(&[&plan]);
        (plan, rewrite)
    }

    /// The rename log in memory, and its persisted body parsed (`None` where
    /// it has none).
    fn rename_log_maps(
        workspace: &Workspace,
    ) -> (HashMap<String, String>, Option<HashMap<String, String>>) {
        let (memory, disk) = rename_log_state(workspace);
        let disk = disk.map(|body| serde_json::from_slice(&body).unwrap());
        (memory, disk)
    }

    /// A rewrite plan, its candidates, a rewrite preview and its targets are
    /// owned values a thread can send and share, and a step's answer and a
    /// rename reservation ones it can send: a plan recorded on one thread
    /// lists and rewrites its candidates on another.
    #[test]
    fn a_rewrite_plan_recorded_on_one_thread_rewrites_on_another() {
        fn sendable<T: Send + Sync + 'static>() {}
        fn sendable_alone<T: Send + 'static>() {}
        sendable::<RewritePlan>();
        sendable::<RewriteCandidates>();
        sendable_alone::<RewriteStep>();
        sendable::<RewritePreview>();
        sendable::<RewriteTarget>();
        sendable_alone::<RenameReservation>();

        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &[],
            &[("old.md", b"# Old\n"), ("src.md", b"see [o](./old.md)\n")],
        );
        let (_, plan) = record_rename(&workspace, "old.md", "new.md");
        let steps = std::thread::spawn({
            let workspace = Arc::clone(&workspace);
            move || {
                let live = ["src.md".to_string()];
                let candidates = workspace
                    .rewrite_candidates(&plan, &live, &never_cancelled)
                    .unwrap();
                candidates
                    .paths
                    .into_iter()
                    .map(|path| {
                        let judgment = workspace.judge_file(&path).unwrap();
                        let step = workspace.rewrite_candidate(&plan, &path, judgment);
                        (path, step)
                    })
                    .collect::<Vec<_>>()
            }
        })
        .join()
        .unwrap();

        assert!(
            matches!(
                steps.as_slice(),
                [(moved, RewriteStep::Unchanged), (linker, RewriteStep::Rewritten(_))]
                    if moved == "new.md" && linker == "src.md"
            ),
            "{steps:?}"
        );
        assert_eq!(
            std::fs::read(root.path().join("src.md")).unwrap(),
            b"see [o](./new.md)\n"
        );
    }

    /// The record of renamed plans puts each of their pairs in the rename
    /// log, in memory and in its file, and a workspace opened again reads
    /// them; a second recorded rename of a file onward leaves its first name
    /// mapped to its last; a record of no plan writes nothing.
    #[test]
    fn recording_renames_logs_their_pairs_in_memory_and_on_disk() {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        let root = workspace_dir.path();
        plant(
            root,
            &["dest"],
            &[
                ("a.md", b"# a\n"),
                ("src/x.md", b"# x\n"),
                ("src/sub/y.txt", b"y\n"),
            ],
        );

        let (file, _) = record_rename(&workspace, "a.md", "dest/a.md");
        let (folder, _) = record_rename(&workspace, "src", "dest/src");
        let pairs: HashMap<String, String> = file
            .renamed()
            .iter()
            .chain(folder.renamed())
            .cloned()
            .collect();
        assert_eq!(pairs.len(), 3, "{pairs:?}");
        assert_eq!(
            rename_log_maps(&workspace),
            (pairs.clone(), Some(pairs.clone()))
        );

        drop(workspace);
        let workspace = lib.open_workspace(root).unwrap();
        assert_eq!(
            rename_log_maps(&workspace),
            (pairs.clone(), Some(pairs.clone()))
        );

        record_rename(&workspace, "dest/a.md", "b.md");
        let mut onward = pairs;
        onward.insert("a.md".into(), "b.md".into());
        onward.insert("dest/a.md".into(), "b.md".into());
        assert_eq!(rename_log_maps(&workspace), (onward.clone(), Some(onward)));

        let log_file = workspace.paths.graph_dir.join(RENAME_LOG_FILE);
        std::fs::write(&log_file, b"{\"kept\":\"as written\"}").unwrap();
        workspace.record_renames(&[]);
        assert_eq!(
            std::fs::read(&log_file).unwrap(),
            b"{\"kept\":\"as written\"}"
        );
    }

    /// An empty folder named like a note, renamed and recorded, is logged by
    /// its one pair, and the candidates of its rewrite do not list it.
    #[test]
    fn a_recorded_empty_folder_named_like_a_note_is_logged_and_no_candidate() {
        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &["n.md", "dest"], &[]);
        let (plan, rewrite) = record_rename(&workspace, "n.md", "dest/n.md");

        let pair = ("n.md".to_string(), "dest/n.md".to_string());
        assert_eq!(plan.renamed().to_vec(), vec![pair.clone()]);
        let logged = HashMap::from([pair]);
        assert_eq!(rename_log_maps(&workspace), (logged.clone(), Some(logged)));
        let candidates = workspace
            .rewrite_candidates(&rewrite, &[], &never_cancelled)
            .unwrap();
        assert_eq!(
            candidates,
            RewriteCandidates {
                paths: Vec::new(),
                complete: true
            }
        );
    }

    /// The rewrite of a recorded rename gives a text that links to the moved
    /// file by a markdown link, an anchor, a wiki stem or a workspace-rooted
    /// link the strings the one-call rename's tests pin, the moved file's own
    /// relative link to a file that did not move resolved from its old
    /// folder; a path no file has answers by the text alone, and a text with
    /// no link the rename moved answers `None`. Nothing is written.
    #[test]
    fn a_rewrite_plan_rewrites_links_as_the_one_call_rename_does() {
        for (from, to, path, text, rewritten) in [
            (
                "old.md",
                "new.md",
                "src.md",
                "see [target](./old.md) for context\n",
                "see [target](./new.md) for context\n",
            ),
            (
                "old.md",
                "new.md",
                "src.md",
                "see [target](./old.md#section-2) for context\n",
                "see [target](./new.md#section-2) for context\n",
            ),
            (
                "old.md",
                "archive/old.md",
                "src.md",
                "see [[old]] for context\n",
                "see [[./archive/old]] for context\n",
            ),
            (
                "old.md",
                "deep/new.md",
                "notes/src.md",
                "see [target](/old.md) for context\n",
                "see [target](../deep/new.md) for context\n",
            ),
            (
                "old.md",
                "deep/new.md",
                "nowhere/ghost.md",
                "see [t](../old.md)\n",
                "see [t](../deep/new.md)\n",
            ),
            (
                "A",
                "deep/B",
                "deep/B/x.md",
                "see [s](../shared/note.md)\n",
                "see [s](../../shared/note.md)\n",
            ),
        ] {
            let (_cfg, root, workspace) = fixture();
            plant(
                root.path(),
                &["archive", "deep"],
                &[
                    ("old.md", b"# Old\n"),
                    ("A/x.md", b"see [s](../shared/note.md)\n"),
                    ("shared/note.md", b"# Shared\n"),
                ],
            );
            let (_, plan) = record_rename(&workspace, from, to);
            let tree = tree_below(root.path());

            assert_eq!(
                plan.rewrite(path, text).as_deref(),
                Some(rewritten),
                "{from} -> {to}: {path}"
            );
            assert_eq!(
                plan.rewrite(
                    "elsewhere.md",
                    "see [x](./other.md), [[other]] and [s](shared/note.md)\n"
                ),
                None,
                "{from} -> {to}"
            );
            assert_eq!(tree_below(root.path()), tree, "{from} -> {to}");
        }
    }

    /// After a reindex, the candidates of a recorded folder rename are the
    /// note that links into it by a markdown link, the note that links by a
    /// wiki stem, the moved note and each indexable path of `live` (one given
    /// twice, one the graph finds too), each once and sorted; the moved image
    /// and a `live` path that is not a note are not listed. A `live` path
    /// spelled with a leading `./` beside its plain spelling, and a moved
    /// note's path so spelled, are each listed once, plainly spelled.
    #[test]
    fn the_candidates_of_a_recorded_folder_rename_are_its_linkers_moved_notes_and_live_paths() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &[],
            &[
                ("A/x.md", b"# X\n"),
                ("A/cat.png", b"\x89PNG\r\n\x1a\n"),
                ("md.md", b"see [x](A/x.md)\n"),
                ("wiki.md", b"see [[A/x]]\n"),
                ("other.md", b"# Other\n"),
            ],
        );
        workspace.reindex(None).unwrap();
        let (_, plan) = record_rename(&workspace, "A", "B");

        let expected = RewriteCandidates {
            paths: ["B/x.md", "live.md", "md.md", "wiki.md"]
                .map(String::from)
                .to_vec(),
            complete: true,
        };
        let live = ["live.md", "live.md", "md.md", "photo.png"].map(String::from);
        let candidates = workspace
            .rewrite_candidates(&plan, &live, &never_cancelled)
            .unwrap();
        assert_eq!(candidates, expected);

        let spelled = ["./live.md", "live.md", "./B/x.md"].map(String::from);
        let candidates = workspace
            .rewrite_candidates(&plan, &spelled, &never_cancelled)
            .unwrap();
        assert_eq!(candidates, expected);
    }

    /// A note an earlier recorded rename moved, linking to the file a later
    /// one moves, is a candidate at its current path.
    #[test]
    fn a_note_an_earlier_recorded_rename_moved_is_a_candidate_at_its_current_path() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &["archive"],
            &[
                ("notes/beta.md", b"# Beta\n"),
                ("friends/alice.md", b"ref [beta](../notes/beta.md)\n"),
            ],
        );
        workspace.reindex(None).unwrap();
        record_rename(&workspace, "friends/alice.md", "archive/alice-2.md");
        let (_, plan) = record_rename(&workspace, "notes/beta.md", "archive/beta.md");

        let candidates = workspace
            .rewrite_candidates(&plan, &[], &never_cancelled)
            .unwrap();
        assert_eq!(
            candidates,
            RewriteCandidates {
                paths: vec!["archive/alice-2.md".into(), "archive/beta.md".into()],
                complete: true
            }
        );
    }

    /// A cancel that answers yes ends the candidates as `Cancelled`, and a
    /// graph that cannot be read (its `edges` table dropped through a second
    /// connection) leaves them incomplete, the moved file and the `live`
    /// path still listed.
    #[test]
    fn a_cancel_ends_the_candidates_and_an_unreadable_graph_leaves_them_incomplete() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &["dest"],
            &[("a.md", b"# A\n"), ("src.md", b"see [a](a.md)\n")],
        );
        workspace.reindex(None).unwrap();
        let (_, plan) = record_rename(&workspace, "a.md", "dest/a.md");
        let live = ["live.md".to_string()];

        let cancelled = workspace.rewrite_candidates(&plan, &live, &|| true);
        assert!(
            matches!(cancelled, Err(ChanError::Cancelled)),
            "{cancelled:?}"
        );
        let readable = workspace
            .rewrite_candidates(&plan, &live, &never_cancelled)
            .unwrap();
        assert_eq!(
            readable,
            RewriteCandidates {
                paths: ["dest/a.md", "live.md", "src.md"]
                    .map(String::from)
                    .to_vec(),
                complete: true
            }
        );

        let graph = rusqlite::Connection::open(&workspace.paths.graph_db).unwrap();
        graph.execute("DROP TABLE edges", []).unwrap();
        drop(graph);
        let unreadable = workspace
            .rewrite_candidates(&plan, &live, &never_cancelled)
            .unwrap();
        assert_eq!(
            unreadable,
            RewriteCandidates {
                paths: vec!["dest/a.md".into(), "live.md".into()],
                complete: false
            }
        );
    }

    /// `(planning path, planned path, live)` rows, owned, to compare with
    /// [`RewritePreview::listed`].
    fn preview_rows(rows: &[(&str, &str, bool)]) -> Vec<(String, String, bool)> {
        rows.iter()
            .map(|(now, planned, live)| (now.to_string(), planned.to_string(), *live))
            .collect()
    }

    /// Each target's `(path, planned_at, is_live)`, in its order.
    fn target_rows(targets: Vec<RewriteTarget>) -> Vec<(String, String, bool)> {
        targets
            .into_iter()
            .map(|target| {
                (
                    target.path().to_string(),
                    target.planned_at().to_string(),
                    target.is_live(),
                )
            })
            .collect()
    }

    /// A preview's `stands` reserves the publication where the rename log's
    /// revision is the even one it read, and the revision is then odd; while
    /// that reservation is held a fresh preview reads the odd revision and
    /// does not stand, also once the reservation is dropped; dropping it
    /// makes the revision the read one plus two, and the first preview then
    /// stands no more; a preview followed by a one-call rename, which moves
    /// the revision by two, does not stand, and one taken after it does.
    #[test]
    fn a_preview_stands_only_at_the_even_revision_it_read() {
        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &[], &[("a.md", b"# a\n"), ("x.md", b"# x\n")]);
        let plans = [workspace
            .plan_rename("a.md", "b.md", None, &never_cancelled)
            .unwrap()];
        let preview = || {
            workspace
                .preview_rewrite(&plans, &|_| false, &never_cancelled)
                .unwrap()
        };
        let revision = || workspace.rename_log_revision.load(Ordering::Acquire);
        let read = revision();
        assert_eq!(read, 0);

        let first = preview();
        let reservation = first.stands();
        let reserved = revision();
        let while_held = preview();
        assert!(
            reservation.is_some(),
            "a preview at the even revision it read did not stand"
        );
        assert_eq!(reserved, read + 1, "a reservation left the revision even");
        assert!(
            while_held.stands().is_none(),
            "a preview read while a reservation was held stood"
        );

        drop(reservation);
        assert_eq!(
            revision(),
            read + 2,
            "dropping the reservation did not move the revision to the next even one"
        );
        assert!(
            first.stands().is_none(),
            "a preview stood a second time once its reservation was finished"
        );
        assert!(
            while_held.stands().is_none(),
            "a preview read while a reservation was held stood once it was dropped"
        );
        assert_eq!(revision(), read + 2);

        let before_rename = preview();
        workspace.rename_with_link_rewrite("x.md", "y.md").unwrap();
        assert_eq!(revision(), read + 4);
        assert!(
            before_rename.stands().is_none(),
            "a preview stood after a one-call rename changed the log"
        );
        let after_rename = preview().stands();
        assert!(after_rename.is_some());
        drop(after_rename);
        assert_eq!(revision(), read + 6);
    }

    /// A preview lists, each once at its path at planning: a backlink by a
    /// markdown link and one by a wiki stem; a backlink an earlier recorded
    /// rename moved, at its current path, which the log also names as a
    /// destination; and the moved file, at its old path, planned at its new
    /// one and never live though `live` takes its old path. A destination
    /// that is not a note is not listed.
    #[test]
    fn a_preview_lists_backlinks_and_moved_sources_once_at_their_current_paths() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &["u", "archive"],
            &[
                ("t.md", b"# T\n"),
                ("n.md", b"see [t](t.md)\n"),
                ("w.md", b"see [[t]]\n"),
                ("a.md", b"see [t](t.md)\n"),
                ("old.png", b"\x89PNG\r\n\x1a\n"),
            ],
        );
        workspace.reindex(None).unwrap();
        record_rename(&workspace, "a.md", "archive/a.md");
        record_rename(&workspace, "old.png", "pic.png");
        let plans = [workspace
            .plan_rename("t.md", "u/t.md", None, &never_cancelled)
            .unwrap()];

        let preview = workspace
            .preview_rewrite(
                &plans,
                &|path| path == "n.md" || path == "t.md",
                &never_cancelled,
            )
            .unwrap();
        assert_eq!(
            preview.listed(),
            preview_rows(&[
                ("archive/a.md", "archive/a.md", false),
                ("n.md", "n.md", true),
                ("t.md", "u/t.md", false),
                ("w.md", "w.md", false),
            ])
        );
    }

    /// A destination the rename log names is a candidate where a regular
    /// file or a live session is at it, whatever the graph holds: (a) a
    /// renamed backlink whose old name was forgotten and whose new name was
    /// never indexed; (b) the same with an unrelated note indexed at the old
    /// name; (c) a destination whose former occupant's row the graph keeps
    /// with no edge. With no file at it, it is a candidate only where `live`
    /// takes it.
    #[test]
    fn a_preview_takes_each_live_destination_whatever_the_graph_holds() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &["u"],
            &[("t.md", b"# T\n"), ("b.md", b"see [t](t.md)\n")],
        );
        workspace.reindex(None).unwrap();
        record_rename(&workspace, "b.md", "y.md");
        workspace.forget_file("b.md").unwrap();
        let graph = workspace.graph().unwrap();
        assert_eq!(
            (
                graph.node_kind("b.md").unwrap(),
                graph.node_kind("y.md").unwrap()
            ),
            (None, None)
        );
        let plans = [workspace
            .plan_rename("t.md", "u/t.md", None, &never_cancelled)
            .unwrap()];
        let listed = |live: &dyn Fn(&str) -> bool| {
            workspace
                .preview_rewrite(&plans, live, &never_cancelled)
                .unwrap()
                .listed()
        };
        let with_y = preview_rows(&[("t.md", "u/t.md", false), ("y.md", "y.md", false)]);
        assert_eq!(
            listed(&|_| false),
            with_y,
            "(a) a destination the graph holds under no name was left out"
        );

        plant(root.path(), &[], &[("b.md", b"# B\n")]);
        workspace.index_file("b.md").unwrap();
        assert_eq!(
            (
                graph.node_kind("b.md").unwrap(),
                graph.node_kind("y.md").unwrap()
            ),
            (Some(crate::graph::NodeKind::File), None)
        );
        assert_eq!(
            listed(&|_| false),
            with_y,
            "(b) a destination was left out where the graph holds a node at its old name"
        );

        std::fs::remove_file(root.path().join("y.md")).unwrap();
        assert_eq!(
            listed(&|_| false),
            preview_rows(&[("t.md", "u/t.md", false)]),
            "a destination with no file and no session was listed"
        );
        assert_eq!(
            listed(&|path| path == "y.md"),
            preview_rows(&[("t.md", "u/t.md", false), ("y.md", "y.md", true)]),
            "a live destination with no file was left out"
        );

        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &["u"],
            &[
                ("t.md", b"# T\n"),
                ("b.md", b"see [t](t.md)\n"),
                ("y.md", b"# Y\n"),
            ],
        );
        workspace.reindex(None).unwrap();
        std::fs::remove_file(root.path().join("y.md")).unwrap();
        record_rename(&workspace, "b.md", "y.md");
        workspace.forget_file("b.md").unwrap();
        let graph = workspace.graph().unwrap();
        assert_eq!(
            graph.node_kind("y.md").unwrap(),
            Some(crate::graph::NodeKind::File)
        );
        assert_eq!(
            graph
                .edges_to(&["t.md".to_string()], &[crate::graph::EdgeKind::Link])
                .unwrap(),
            []
        );
        let plans = [workspace
            .plan_rename("t.md", "u/t.md", None, &never_cancelled)
            .unwrap()];
        let preview = workspace
            .preview_rewrite(&plans, &|_| false, &never_cancelled)
            .unwrap();
        assert_eq!(
            preview.listed(),
            preview_rows(&[("t.md", "u/t.md", false), ("y.md", "y.md", false)]),
            "(c) a destination was left out where the graph keeps a row at it"
        );
    }

    /// Every graph batch of a preview and its step after them read one
    /// snapshot: a link committed at that step, by the graph's writer, is not
    /// seen by the step's own read through the planning's snapshot nor
    /// listed, and an observer opened afterwards finds it.
    #[test]
    fn a_preview_reads_every_batch_and_its_seam_in_one_snapshot() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &["u"],
            &[("t.md", b"# T\n"), ("n.md", b"see [t](t.md)\n")],
        );
        workspace.reindex(None).unwrap();
        plant(root.path(), &[], &[("y.md", b"see [t](t.md)\n")]);
        let plans = [workspace
            .plan_rename("t.md", "u/t.md", None, &never_cancelled)
            .unwrap()];
        let target = ["t.md".to_string()];
        let link = crate::graph::EdgeKind::Link;
        let seen = Arc::new(std::sync::Mutex::new(None));
        let hook = rewrite_preview_hooks::after_batches(&workspace, {
            let workspace = Arc::clone(&workspace);
            let seen = Arc::clone(&seen);
            let target = target.clone();
            move |snapshot| {
                let edge = crate::graph::Edge {
                    src: "y.md".to_string(),
                    dst: "t.md".to_string(),
                    kind: link,
                    anchor: None,
                };
                workspace
                    .graph()
                    .unwrap()
                    .replace_file(FileRecord {
                        rel: "y.md",
                        title: None,
                        mtime: Some(1),
                        size: Some(1),
                        node_kind: crate::graph::NodeKind::File,
                        outgoing: &[edge],
                        headings: &[],
                        emails: None,
                        aliases: None,
                    })
                    .unwrap();
                let sources: Vec<String> = snapshot
                    .edges_to(&target, &[link])
                    .unwrap()
                    .into_iter()
                    .map(|edge| edge.src)
                    .collect();
                *seen.lock().unwrap() = Some(sources);
            }
        });

        let preview = workspace
            .preview_rewrite(&plans, &|_| false, &never_cancelled)
            .unwrap();
        drop(hook);
        let observed: Vec<String> = crate::graph::GraphObserver::open(&workspace.paths.graph_db)
            .unwrap()
            .edges_to(&target, &[link])
            .unwrap()
            .into_iter()
            .map(|edge| edge.src)
            .collect();

        assert_eq!(
            seen.lock().unwrap().clone(),
            Some(vec!["n.md".to_string()]),
            "the step after the batches read a commit made after they read"
        );
        assert_eq!(
            preview.listed(),
            preview_rows(&[("n.md", "n.md", false), ("t.md", "u/t.md", false)])
        );
        assert_eq!(observed, ["n.md", "y.md"]);
    }

    /// A cancel that answers yes ends a preview as `Cancelled`; a graph
    /// fault fails it with the graph's error, and once the fault is lifted
    /// it answers; a graph whose `edges` table was dropped through a second
    /// connection fails it. No part of a listing is answered.
    #[test]
    fn a_preview_fails_on_a_cancel_and_on_a_graph_it_cannot_read() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &["u"],
            &[("t.md", b"# T\n"), ("n.md", b"see [t](t.md)\n")],
        );
        workspace.reindex(None).unwrap();
        let plans = [workspace
            .plan_rename("t.md", "u/t.md", None, &never_cancelled)
            .unwrap()];
        let preview =
            |cancelled: &dyn Fn() -> bool| workspace.preview_rewrite(&plans, &|_| false, cancelled);

        let cancelled = preview(&|| true);
        assert!(
            matches!(cancelled, Err(ChanError::Cancelled)),
            "{cancelled:?}"
        );

        let fault = rewrite_preview_hooks::fail_graph(&workspace);
        let faulted = preview(&never_cancelled);
        assert!(
            matches!(faulted, Err(ChanError::Graph(_))),
            "a preview whose graph batch failed answered: {faulted:?}"
        );
        drop(fault);
        let lifted = preview(&never_cancelled).unwrap();
        assert_eq!(
            lifted.listed(),
            preview_rows(&[("n.md", "n.md", false), ("t.md", "u/t.md", false)])
        );

        let graph = rusqlite::Connection::open(&workspace.paths.graph_db).unwrap();
        graph.execute("DROP TABLE edges", []).unwrap();
        drop(graph);
        let unreadable = preview(&never_cancelled);
        assert!(
            unreadable.is_err(),
            "a preview of an unreadable graph answered: {unreadable:?}"
        );
    }

    /// A preview asks its cancel before it reads anything: with no plan and
    /// an empty log, where nothing after would ask it, a cancel that answers
    /// yes is `Cancelled` at its first poll; with a plan of 4000 pairs while
    /// another thread holds the rename log's mutex, it is `Cancelled` at its
    /// first poll without waiting for the mutex. Neither takes its pin
    /// allowance, so the descriptor table is not scanned either.
    #[test]
    fn a_preview_cancelled_at_its_start_reads_nothing() {
        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &[], &[("a.md", b"a\n")]);
        let mut plan = workspace
            .plan_rename("a.md", "b.md", None, &never_cancelled)
            .unwrap();
        plan.renamed = (0..4000)
            .map(|i| (format!("d/{i}.md"), format!("e/{i}.md")))
            .collect();

        let reads = || rewrite_preview_hooks::allowance_reads(&workspace);

        let read = reads();
        let polls = std::cell::Cell::new(0);
        let answer = workspace.preview_rewrite(&[], &|_| false, &|| {
            polls.set(polls.get() + 1);
            true
        });
        let empty = (
            (matches!(answer, Err(ChanError::Cancelled)), polls.get()),
            reads() - read,
        );

        // The planning runs on its own thread while this one holds the log's
        // mutex; its answer is read for at most 5 s before the mutex goes.
        let read = reads();
        let (sent, answered) = std::sync::mpsc::channel();
        let held = workspace.rename_log.lock().unwrap();
        let planning = std::thread::spawn({
            let workspace = Arc::clone(&workspace);
            move || {
                let polls = std::cell::Cell::new(0);
                let answer = workspace.preview_rewrite(&[plan], &|_| false, &|| {
                    polls.set(polls.get() + 1);
                    true
                });
                let cancelled = matches!(answer, Err(ChanError::Cancelled));
                let _ = sent.send((cancelled, polls.get()));
            }
        });
        let locked = answered.recv_timeout(std::time::Duration::from_secs(5));
        drop(held);
        planning.join().unwrap();
        let locked = (locked, reads() - read);

        assert_eq!(
            (empty, locked),
            (((true, 1), 0), (Ok((true, 1)), 0)),
            "a preview with no plan, and one under a held log, as ((cancelled, polls), \
             allowance reads)"
        );
    }

    /// A preview asks its cancel before it takes a graph reader: over a plan
    /// of 4000 pairs and an empty log, a yes at its first poll, at a poll
    /// inside the redirect of the pairs into the log, or at the poll just
    /// before the checkout is `Cancelled` with no checkout taken; never
    /// cancelled, it answers and takes one.
    #[test]
    fn a_preview_cancelled_before_its_graph_reads_takes_no_reader() {
        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &[], &[("a.md", b"a\n")]);
        let mut plan = workspace
            .plan_rename("a.md", "b.md", None, &never_cancelled)
            .unwrap();
        plan.renamed = (0..4000)
            .map(|i| (format!("d/{i}.md"), format!("e/{i}.md")))
            .collect();
        let plans = [plan];
        let reached = || rewrite_preview_hooks::graph_checkouts(&workspace);
        // The preview's answer, the polls it made and the checkouts it took,
        // with a cancel that answers yes at the poll `yes` alone.
        let preview = |yes: Option<usize>| {
            let polls = std::cell::Cell::new(0);
            let before = reached();
            let answer = workspace.preview_rewrite(&plans, &|_| false, &|| {
                polls.set(polls.get() + 1);
                Some(polls.get()) == yes
            });
            let answer = match answer {
                Ok(_) => "answered",
                Err(ChanError::Cancelled) => "cancelled",
                Err(_) => "failed",
            };
            (answer, polls.get(), reached() - before)
        };

        // The first poll, one per 1024 pairs of the redirect over the empty
        // log, then the one before the checkout.
        let before_checkout = 1 + 4000usize.div_ceil(REDIRECT_PAIRS_PER_POLL) + 1;
        let first = preview(Some(1));
        let in_redirect = preview(Some(3));
        let at_checkout = preview(Some(before_checkout));
        let (answered, polls, checkouts) = preview(None);
        eprintln!("a preview never cancelled polled {polls} times");

        assert_eq!(
            (first, in_redirect, at_checkout, (answered, checkouts)),
            (
                ("cancelled", 1, 0),
                ("cancelled", 3, 0),
                ("cancelled", before_checkout, 0),
                ("answered", 1)
            ),
            "previews cancelled at the first poll, in the redirect and before the checkout \
             as (answer, polls, checkouts), and one never cancelled as (answer, checkouts)"
        );
    }

    /// The one-pass redirect of a move's pairs into the rename log is the
    /// log [`redirect`] leaves after each pair in turn: over 4000 pairs and
    /// a log of 500 entries some of which the pairs meet, over chains across
    /// items, over a swap, a key planned twice, a pair onto itself and a
    /// pair onto an earlier pair's old path, and over pseudo-random series
    /// of a dozen names where repeats, cycles and collisions with the log
    /// all occur. It asks its cancel before each 1024 pairs and each 1024
    /// log entries, stops at a yes, and asks nothing over no pair and an
    /// empty log.
    #[test]
    fn a_redirected_log_is_the_log_redirected_one_pair_at_a_time() {
        type Map = HashMap<String, String>;
        fn sequential(log: &Map, pairs: &[(String, String)]) -> Map {
            let mut map = log.clone();
            for (old, new) in pairs {
                redirect(&mut map, old, new);
            }
            map
        }
        fn spelled(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(old, new)| (old.to_string(), new.to_string()))
                .collect()
        }
        // The cases whose one-pass map is not the pair-by-pair one.
        let mut unequal: Vec<String> = Vec::new();
        let mut check = |case: String, log: &Map, items: &[Vec<(String, String)>]| {
            let one_pass = redirected(log, items.iter().flatten(), &never_cancelled);
            if one_pass.ok() != Some(sequential(log, &items.concat())) {
                unequal.push(case);
            }
        };

        // Earlier renames into the moved folder, entries the pairs set
        // again, entries onto a planned destination, and the rest apart.
        let moved: Vec<(String, String)> = (0..4000)
            .map(|i| (format!("d/{i}.md"), format!("e/{i}.md")))
            .collect();
        let mut log = Map::new();
        log.extend((0..100).map(|j| (format!("old/{j}.md"), format!("d/{j}.md"))));
        log.extend((1000..1050).map(|j| (format!("d/{j}.md"), format!("f/{j}.md"))));
        log.extend((2000..2010).map(|j| (format!("g/{j}.md"), format!("e/{j}.md"))));
        log.extend((0..340).map(|j| (format!("x/{j}.md"), format!("y/{j}.md"))));
        assert_eq!(log.len(), 500);
        check(
            "(a) 4000 pairs over 500 entries".to_string(),
            &log,
            std::slice::from_ref(&moved),
        );

        check(
            "(b) chains across items".to_string(),
            &Map::from([
                ("p".to_string(), "a".to_string()),
                ("q".to_string(), "c".to_string()),
            ]),
            &[
                spelled(&[("a", "b")]),
                spelled(&[("b", "c")]),
                spelled(&[("c", "d"), ("x", "a")]),
            ],
        );

        let overlapped = Map::from([
            ("p".to_string(), "a".to_string()),
            ("q".to_string(), "b".to_string()),
            ("a".to_string(), "z".to_string()),
        ]);
        for (case, pairs) in [
            ("(c) a swap", spelled(&[("a", "b"), ("b", "a")])),
            (
                "(c) a key planned twice",
                spelled(&[("a", "b"), ("a", "c")]),
            ),
            ("(c) a pair onto itself", spelled(&[("a", "a")])),
            (
                "(c) a pair onto an earlier old",
                spelled(&[("a", "b"), ("c", "a")]),
            ),
        ] {
            check(case.to_string(), &overlapped, &[pairs]);
        }

        // A fixed-seed linear congruential generator over 12 names.
        let names: Vec<String> = (0..12).map(|i| format!("n{i}.md")).collect();
        for seed in 0..20u64 {
            let mut state = seed;
            let mut next = |bound: usize| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (state >> 33) as usize % bound
            };
            let log: Map = (0..next(21))
                .map(|_| (names[next(12)].clone(), names[next(12)].clone()))
                .collect();
            let series: Vec<(String, String)> = (0..next(301))
                .map(|_| (names[next(12)].clone(), names[next(12)].clone()))
                .collect();
            let items: Vec<Vec<(String, String)>> =
                series.chunks(next(40) + 1).map(<[_]>::to_vec).collect();
            eprintln!(
                "series {seed}: {} pairs in {} items over {} entries",
                series.len(),
                items.len(),
                log.len()
            );
            check(format!("(d) series {seed}"), &log, &items);
        }

        let counted = |log: &Map, pairs: &[(String, String)], yes: bool| {
            let polls = std::cell::Cell::new(0);
            let answer = redirected(log, pairs, &|| {
                polls.set(polls.get() + 1);
                yes
            });
            (answer, polls.get())
        };
        let (_, never) = counted(&log, &moved, false);
        let (answer, polls) = counted(&log, &moved, true);
        let yes_first = (matches!(answer, Err(ChanError::Cancelled)), polls);
        let (answer, polls) = counted(&Map::new(), &[], false);
        let nothing = (answer.ok().map(|map| map.len()), polls);

        assert_eq!(
            (unequal, never, yes_first, nothing),
            (
                Vec::<String>::new(),
                4000usize.div_ceil(REDIRECT_PAIRS_PER_POLL)
                    + 500usize.div_ceil(REDIRECT_PAIRS_PER_POLL),
                (true, 1),
                (Some(0), 0)
            ),
            "(cases unequal to the pair-by-pair redirect, polls never cancelled over 4000 \
             pairs and 500 entries, a yes at the first poll as (cancelled, polls), no pair \
             and no log as (entries, polls))"
        );
    }

    /// A preview's projection counts a moved file only where its item
    /// renamed and takes paths through the renamed items alone: with only
    /// the first of three planned items renamed, its moved file is at its
    /// new path, a backlink whose own item did not rename stays at its old
    /// path, and a file only the unrenamed items moved is not listed; with
    /// all three renamed every moved file is at its new path.
    #[test]
    fn a_preview_projects_through_the_renames_that_recorded() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &["d"],
            &[
                ("t.md", b"# T\n"),
                ("n.md", b"see [t](t.md)\n"),
                ("s.md", b"# S\n"),
            ],
        );
        workspace.reindex(None).unwrap();
        let plans =
            [("t.md", "d/t.md"), ("n.md", "d/n.md"), ("s.md", "d/s.md")].map(|(from, to)| {
                workspace
                    .plan_rename(from, to, None, &never_cancelled)
                    .unwrap()
            });
        let preview = || {
            workspace
                .preview_rewrite(&plans, &|_| false, &never_cancelled)
                .unwrap()
        };

        assert_eq!(
            target_rows(preview().project(&[&plans[0]])),
            preview_rows(&[("d/t.md", "t.md", false), ("n.md", "n.md", false)]),
            "a projection went through an item that did not rename"
        );
        assert_eq!(
            target_rows(preview().project(&plans.iter().collect::<Vec<_>>())),
            preview_rows(&[
                ("d/n.md", "n.md", false),
                ("d/s.md", "s.md", false),
                ("d/t.md", "t.md", false),
            ])
        );
    }

    /// Each target's `(path, is_live, pin_node)`, in its order.
    fn identity_rows(targets: &[RewriteTarget]) -> Vec<(String, bool, Option<crate::FileNode>)> {
        targets
            .iter()
            .map(|target| {
                (
                    target.path().to_string(),
                    target.is_live(),
                    target.pin_node(),
                )
            })
            .collect()
    }

    /// A preview pins its candidates' files in planned-path order within its
    /// allowance: with the descriptor table's allowance both backlinks and
    /// the moved file are pinned, and dropping the preview lets every pin
    /// go; with an allowance of one only the first by planned path is, and
    /// its target keeps that pin on the file planning judged until the pin
    /// is let go.
    #[test]
    fn rewrite_pins_are_given_in_planned_order_within_their_allowance() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &["u"],
            &[
                ("t.md", b"# T\n"),
                ("a.md", b"see [t](t.md)\n"),
                ("b.md", b"see [t](t.md)\n"),
            ],
        );
        workspace.reindex(None).unwrap();
        let plan = workspace
            .plan_rename("t.md", "u/t.md", None, &never_cancelled)
            .unwrap();
        let preview = || {
            workspace
                .preview_rewrite(std::slice::from_ref(&plan), &|_| false, &never_cancelled)
                .unwrap()
        };
        let live_pins = || rewrite_pin_hooks::live_pins(&workspace);

        let unbudgeted = preview();
        assert_eq!(
            live_pins(),
            3,
            "the descriptor table's allowance left a candidate unpinned"
        );
        drop(unbudgeted);
        assert_eq!(live_pins(), 0, "a dropped preview kept a pin");

        let budget = rewrite_pin_hooks::budget(&workspace, 1);
        let budgeted = preview();
        drop(budget);
        assert_eq!(
            live_pins(),
            1,
            "a preview held more pins than its allowance"
        );
        assert!(workspace.rename_planned(&plan).unwrap());
        drop(workspace.record_renames(&[&plan]));
        let mut targets = budgeted.project(&[&plan]);
        let a = workspace.judge_file("a.md").unwrap().node();
        assert_eq!(
            identity_rows(&targets),
            [
                ("a.md".to_string(), false, Some(a)),
                ("b.md".to_string(), false, None),
                ("u/t.md".to_string(), false, None),
            ],
            "the pin went to a candidate other than the first by planned path"
        );
        targets[0].let_go_pin();
        assert_eq!(targets[0].pin_node(), None);
        assert_eq!(live_pins(), 0, "a pin let go stayed live");
    }

    /// A moved file keeps the pin planning took of it across its rename:
    /// with another file renamed over its new name after the rename, its
    /// target's pin is still the moved file's, not the file the name holds,
    /// and the reopen the caller runs after the record, which reopens only
    /// a record, leaves it so.
    #[test]
    fn a_moved_source_keeps_its_planning_pin_across_its_rename() {
        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &["u"], &[("t.md", b"# T\n")]);
        let moved = workspace.judge_file("t.md").unwrap().node();
        let plan = workspace
            .plan_rename("t.md", "u/t.md", None, &never_cancelled)
            .unwrap();
        let mut preview = workspace
            .preview_rewrite(std::slice::from_ref(&plan), &|_| false, &never_cancelled)
            .unwrap();
        assert_eq!(
            rewrite_pin_hooks::live_pins(&workspace),
            1,
            "the moved file was not pinned at planning"
        );

        assert!(workspace.rename_planned(&plan).unwrap());
        std::fs::write(root.path().join("x.md"), b"# X\n").unwrap();
        std::fs::rename(root.path().join("x.md"), root.path().join("u/t.md")).unwrap();
        drop(workspace.record_renames(&[&plan]));
        preview.reopen_after_record(&workspace, &[&plan], &never_cancelled);
        let targets = preview.project(&[&plan]);
        let there = workspace.judge_file("u/t.md").unwrap().node();
        assert_ne!(there, moved);
        assert_eq!(
            identity_rows(&targets),
            [("u/t.md".to_string(), false, Some(moved))],
            "the moved file's target lost its planning pin"
        );
    }

    /// A live candidate takes no pin and a moved file, never live, always
    /// takes one. With an allowance of none, a backlink with a file and one
    /// whose file is gone from the disk are both listed, not live, with no
    /// pin. With `live` taking a backlink and the moved file, only the moved
    /// file is pinned, and the backlink whose file is gone is listed, not
    /// live, with no pin, as one past the allowance is.
    #[test]
    fn a_live_candidate_takes_no_pin_and_a_moved_source_always_does() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &["u"],
            &[
                ("t.md", b"# T\n"),
                ("n.md", b"see [t](t.md)\n"),
                ("gone.md", b"see [t](t.md)\n"),
            ],
        );
        workspace.reindex(None).unwrap();
        std::fs::remove_file(root.path().join("gone.md")).unwrap();
        let plan = workspace
            .plan_rename("t.md", "u/t.md", None, &never_cancelled)
            .unwrap();
        let plans = std::slice::from_ref(&plan);
        let live_pins = || rewrite_pin_hooks::live_pins(&workspace);

        let budget = rewrite_pin_hooks::budget(&workspace, 0);
        let unpinned = workspace
            .preview_rewrite(plans, &|_| false, &never_cancelled)
            .unwrap();
        drop(budget);
        assert_eq!(live_pins(), 0, "a preview with no allowance held a pin");
        assert_eq!(
            identity_rows(&unpinned.project(&[])),
            [
                ("gone.md".to_string(), false, None),
                ("n.md".to_string(), false, None),
            ],
            "a backlink with no allowance, or one with no file, was left out, live or pinned"
        );

        let moved = workspace.judge_file("t.md").unwrap().node();
        let preview = workspace
            .preview_rewrite(
                plans,
                &|path| path == "n.md" || path == "t.md",
                &never_cancelled,
            )
            .unwrap();
        assert_eq!(
            live_pins(),
            1,
            "a live candidate was pinned, or the moved file was not"
        );
        assert!(workspace.rename_planned(&plan).unwrap());
        drop(workspace.record_renames(&[&plan]));
        assert_eq!(
            identity_rows(&preview.project(&[&plan])),
            [
                ("gone.md".to_string(), false, None),
                ("n.md".to_string(), true, None),
                ("u/t.md".to_string(), false, Some(moved)),
            ]
        );
    }

    /// A moved file whose item did not rename is live where `live` took it
    /// at planning, its pin let go, since the move left its session where
    /// it was; a moved file whose item renamed never is. Over `t.md` and its
    /// backlink `n.md`, both planned into `u`, with `live` taking `n.md`
    /// alone: (a) with only `t.md` renamed, `n.md` is listed live at its old
    /// path with no pin, and while the targets live only `u/t.md`'s pin
    /// does; (b) with both renamed, `u/n.md` is not live and keeps its pin;
    /// (c) as (a) with an allowance of none, `n.md` is still live and
    /// `u/t.md` unpinned; (d) as (a) with `n.md` holding no link and not
    /// indexed, `n.md`, neither a backlink nor a destination, is not listed.
    #[test]
    fn a_moved_note_whose_item_did_not_rename_is_live_where_planning_took_it() {
        type Rows = Vec<(String, bool, Option<crate::FileNode>)>;

        /// A fresh workspace holding the folder `u`, `t.md`, and `n.md` of
        /// the bytes `n`, planted before the index where `indexed` and after
        /// it otherwise, with `t.md` and `n.md` each planned into `u`.
        fn planted(n: &[u8], indexed: bool) -> (TempDir, TempDir, Arc<Workspace>, [RenamePlan; 2]) {
            let (cfg, root, workspace) = fixture();
            plant(root.path(), &["u"], &[("t.md", b"# T\n")]);
            if indexed {
                plant(root.path(), &[], &[("n.md", n)]);
                workspace.reindex(None).unwrap();
            } else {
                workspace.reindex(None).unwrap();
                plant(root.path(), &[], &[("n.md", n)]);
            }
            let plans = [("t.md", "u/t.md"), ("n.md", "u/n.md")].map(|(from, to)| {
                workspace
                    .plan_rename(from, to, None, &never_cancelled)
                    .unwrap()
            });
            (cfg, root, workspace, plans)
        }

        /// `rows` owned, to compare with [`identity_rows`].
        fn owned(rows: &[(&str, bool, Option<crate::FileNode>)]) -> Rows {
            rows.iter()
                .map(|(path, live, node)| (path.to_string(), *live, *node))
                .collect()
        }

        let taken = |path: &str| path == "n.md";
        let node = |workspace: &Workspace, path: &str| workspace.judge_file(path).unwrap().node();

        // (a) Only `t.md` renamed; the pins are counted while the targets
        // live, then the targets are dropped.
        let (_cfg, _root, workspace, plans) = planted(b"see [t](t.md)\n", true);
        let t_a = node(&workspace, "t.md");
        let preview = workspace
            .preview_rewrite(&plans, &taken, &never_cancelled)
            .unwrap();
        assert!(workspace.rename_planned(&plans[0]).unwrap());
        drop(workspace.record_renames(&[&plans[0]]));
        let targets = preview.project(&[&plans[0]]);
        let refused: (Rows, usize) = (
            identity_rows(&targets),
            rewrite_pin_hooks::live_pins(&workspace),
        );
        drop(targets);

        // (b) Both renamed.
        let (_cfg, _root, workspace, plans) = planted(b"see [t](t.md)\n", true);
        let (t_b, n_b) = (node(&workspace, "t.md"), node(&workspace, "n.md"));
        let preview = workspace
            .preview_rewrite(&plans, &taken, &never_cancelled)
            .unwrap();
        for plan in &plans {
            assert!(workspace.rename_planned(plan).unwrap());
        }
        drop(workspace.record_renames(&[&plans[0], &plans[1]]));
        let targets = preview.project(&[&plans[0], &plans[1]]);
        let renamed: (Rows, usize) = (
            identity_rows(&targets),
            rewrite_pin_hooks::live_pins(&workspace),
        );
        drop(targets);

        // (c) As (a), with an allowance of none over the preview.
        let (_cfg, _root, workspace, plans) = planted(b"see [t](t.md)\n", true);
        let budget = rewrite_pin_hooks::budget(&workspace, 0);
        let preview = workspace
            .preview_rewrite(&plans, &taken, &never_cancelled)
            .unwrap();
        drop(budget);
        assert!(workspace.rename_planned(&plans[0]).unwrap());
        drop(workspace.record_renames(&[&plans[0]]));
        let unbudgeted: Rows = identity_rows(&preview.project(&[&plans[0]]));

        // (d) As (a), with `n.md` holding no link and not indexed.
        let (_cfg, _root, workspace, plans) = planted(b"n\n", false);
        let t_d = node(&workspace, "t.md");
        let preview = workspace
            .preview_rewrite(&plans, &taken, &never_cancelled)
            .unwrap();
        assert!(workspace.rename_planned(&plans[0]).unwrap());
        drop(workspace.record_renames(&[&plans[0]]));
        let unlinked: Rows = identity_rows(&preview.project(&[&plans[0]]));

        assert_eq!(
            (refused, renamed, unbudgeted, unlinked),
            (
                (
                    owned(&[("n.md", true, None), ("u/t.md", false, Some(t_a))]),
                    1
                ),
                (
                    owned(&[("u/n.md", false, Some(n_b)), ("u/t.md", false, Some(t_b))]),
                    2
                ),
                owned(&[("n.md", true, None), ("u/t.md", false, None)]),
                owned(&[("u/t.md", false, Some(t_d))]),
            ),
            "(a) only t.md renamed, as (rows, live pins), (b) both renamed, as (rows, live \
             pins), (c) as (a) with no allowance, (d) as (a) with n.md not a backlink"
        );
    }

    /// Each of `files` planted under `root` beside the folders `d` and `e`,
    /// and `d` planned to `e/d` and previewed with the Windows folder path
    /// selected.
    fn folder_preview(
        root: &Path,
        workspace: &Workspace,
        files: &[(&str, &[u8])],
    ) -> (RenamePlan, RewritePreview) {
        plant(root, &["d", "e"], files);
        let plan = workspace
            .plan_rename("d", "e/d", None, &never_cancelled)
            .unwrap();
        let _windows = rewrite_pin_hooks::windows_folder_path(workspace);
        let preview = workspace
            .preview_rewrite(std::slice::from_ref(&plan), &|_| false, &never_cancelled)
            .unwrap();
        (plan, preview)
    }

    /// The pin node of the target at `path` among `targets`.
    fn pin_at(targets: &[RewriteTarget], path: &str) -> Option<crate::FileNode> {
        targets
            .iter()
            .find(|target| target.path() == path)
            .unwrap_or_else(|| panic!("no target at {path}"))
            .pin_node()
    }

    /// Put `modified` back as the modification time of the file at `path`.
    fn put_back_modified(path: &Path, modified: std::time::SystemTime) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    /// On the Windows folder path a file a folder item of the move holds is
    /// recorded at planning, not pinned, and reopened after the record as
    /// its pin: (a) a folder's file holds no live pin after the preview and
    /// one once reopened at its new name, the file judged there; (b) the
    /// moved file of a file item is pinned at planning, as on any other
    /// path; (c) in a transfer whose folder did not rename, the folder's
    /// file, also a backlink of the file that did, is reopened at its old
    /// name, never at its planned one, which another writer's file holds.
    #[test]
    fn a_folder_descendant_is_recorded_unpinned_and_reopened_as_its_pin() {
        {
            let (_cfg, root, workspace) = fixture();
            let (plan, mut preview) =
                folder_preview(root.path(), &workspace, &[("d/a.md", b"[x](../x.md)\n")]);
            assert_eq!(
                rewrite_pin_hooks::live_pins(&workspace),
                0,
                "a folder's file was pinned at planning on the Windows folder path"
            );
            assert!(workspace.rename_planned(&plan).unwrap());
            drop(workspace.record_renames(&[&plan]));
            preview.reopen_after_record(&workspace, &[&plan], &never_cancelled);
            assert_eq!(
                rewrite_pin_hooks::live_pins(&workspace),
                1,
                "the reopen kept no pin of the recorded file"
            );
            let targets = preview.project(&[&plan]);
            assert_eq!(
                pin_at(&targets, "e/d/a.md"),
                Some(workspace.judge_file("e/d/a.md").unwrap().node()),
                "the reopened pin is not the file at the folder file's new name"
            );
        }

        {
            let (_cfg, root, workspace) = fixture();
            plant(root.path(), &["u"], &[("t.md", b"# T\n")]);
            let plan = workspace
                .plan_rename("t.md", "u/t.md", None, &never_cancelled)
                .unwrap();
            let _windows = rewrite_pin_hooks::windows_folder_path(&workspace);
            let preview = workspace
                .preview_rewrite(std::slice::from_ref(&plan), &|_| false, &never_cancelled)
                .unwrap();
            assert_eq!(
                rewrite_pin_hooks::live_pins(&workspace),
                1,
                "a file move's moved file was recorded in place of pinned"
            );
            drop(preview);
        }

        {
            let (_cfg, root, workspace) = fixture();
            plant(
                root.path(),
                &["d", "e"],
                &[("t.md", b"# T\n"), ("d/a.md", b"[t](../t.md)\n")],
            );
            workspace.reindex(None).unwrap();
            let plans = [
                workspace
                    .plan_rename("t.md", "e/t.md", None, &never_cancelled)
                    .unwrap(),
                workspace
                    .plan_rename("d", "e/d", None, &never_cancelled)
                    .unwrap(),
            ];
            let windows = rewrite_pin_hooks::windows_folder_path(&workspace);
            let mut preview = workspace
                .preview_rewrite(&plans, &|_| false, &never_cancelled)
                .unwrap();
            drop(windows);
            assert!(workspace.rename_planned(&plans[0]).unwrap());
            plant(root.path(), &["e/d"], &[("e/d/a.md", b"[x](../x.md)\n")]);
            drop(workspace.record_renames(&[&plans[0]]));
            preview.reopen_after_record(&workspace, &[&plans[0]], &never_cancelled);
            let targets = preview.project(&[&plans[0]]);
            assert_eq!(
                pin_at(&targets, "d/a.md"),
                Some(workspace.judge_file("d/a.md").unwrap().node()),
                "the folder's file was not reopened at its old name"
            );
        }
    }

    /// On the Windows folder path the reopen refuses another file at the
    /// name that reads the recorded file's length, modification time and
    /// change time: a file of the same bytes, its modification time put
    /// back, renamed over the moved file's new name, with the reuse seam
    /// answering the moved file's change time, reads every field the moved
    /// file read but its node, and the target is left unpinned.
    #[test]
    fn a_folder_descendant_on_another_node_is_refused() {
        let (_cfg, root, workspace) = fixture();
        let body: &[u8] = b"[x](../x.md)\n";
        let (plan, mut preview) = folder_preview(root.path(), &workspace, &[("d/a.md", body)]);
        assert!(workspace.rename_planned(&plan).unwrap());
        let at = root.path().join("e/d/a.md");
        let identity = || rewrite_pin_hooks::identity(&workspace, "e/d/a.md").unwrap();
        let moved = identity();
        let modified = std::fs::metadata(&at).unwrap().modified().unwrap();
        let staged = root.path().join("e/a.md.new");
        std::fs::write(&staged, body).unwrap();
        put_back_modified(&staged, modified);
        std::fs::rename(&staged, &at).unwrap();
        let other = identity();
        let _reuse = rewrite_pin_hooks::reuse(
            &moved,
            &other,
            rewrite_pin_hooks::Reuse {
                node: false,
                changed: true,
            },
        );
        let seen = identity();
        assert_eq!(seen.size(), moved.size(), "the lengths differ");
        assert_eq!(
            seen.modified(),
            moved.modified(),
            "the modification times differ"
        );
        assert_eq!(seen.changed(), moved.changed(), "the change times differ");
        assert!(
            !seen.same_node(&moved),
            "the replacement is on the moved node"
        );

        drop(workspace.record_renames(&[&plan]));
        preview.reopen_after_record(&workspace, &[&plan], &never_cancelled);
        let targets = preview.project(&[&plan]);
        assert_eq!(
            pin_at(&targets, "e/d/a.md"),
            None,
            "a file on another node was reopened as the moved file's pin"
        );
        assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 0);
    }

    /// On the Windows folder path the reopen refuses a file whose change
    /// time is not the recorded one: the moved file unlinked once the
    /// clock has passed its times and a note of the same bytes made at its
    /// name, its modification time put back, with the reuse seam answering
    /// the moved file's node, reads the moved file's node, length and
    /// modification time and another change time, and the target is left
    /// unpinned.
    #[test]
    fn a_folder_descendant_whose_change_time_differs_is_refused() {
        let (_cfg, root, workspace) = fixture();
        let body: &[u8] = b"[x](../x.md)\n";
        let (plan, mut preview) = folder_preview(root.path(), &workspace, &[("d/a.md", body)]);
        assert!(workspace.rename_planned(&plan).unwrap());
        let at = root.path().join("e/d/a.md");
        let identity = || rewrite_pin_hooks::identity(&workspace, "e/d/a.md").unwrap();
        let moved = identity();
        let modified = std::fs::metadata(&at).unwrap().modified().unwrap();
        rewrite_pin_hooks::wait_until_writes_are_stamped_after(&at);
        std::fs::remove_file(&at).unwrap();
        std::fs::write(&at, body).unwrap();
        put_back_modified(&at, modified);
        let other = identity();
        let _reuse = rewrite_pin_hooks::reuse(
            &moved,
            &other,
            rewrite_pin_hooks::Reuse {
                node: true,
                changed: false,
            },
        );
        let seen = identity();
        assert!(
            seen.same_node(&moved),
            "the new note is not on the moved node"
        );
        assert_eq!(seen.size(), moved.size(), "the lengths differ");
        assert_eq!(
            seen.modified(),
            moved.modified(),
            "the modification times differ"
        );
        assert_ne!(
            seen.changed(),
            moved.changed(),
            "the change times are the same"
        );

        drop(workspace.record_renames(&[&plan]));
        preview.reopen_after_record(&workspace, &[&plan], &never_cancelled);
        let targets = preview.project(&[&plan]);
        assert_eq!(
            pin_at(&targets, "e/d/a.md"),
            None,
            "a file with another change time was reopened as the moved file's pin"
        );
        assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 0);
    }

    /// On the Windows folder path the reopen refuses other bytes even where
    /// all four fields of the identity are the recorded ones: a note of
    /// other bytes of the same length, among them a link the move would
    /// rewrite, made at the moved file's name after its unlink, its
    /// modification time put back, with the reuse seam answering the moved
    /// file's node and change time, reads the moved file's node, length,
    /// modification time and change time, and the target is left unpinned.
    #[test]
    fn a_folder_descendant_with_other_bytes_and_all_four_fields_is_refused() {
        let (_cfg, root, workspace) = fixture();
        let body: &[u8] = b"[x](../x.md)\n";
        let other_body: &[u8] = b"[y](../x.md)\n";
        assert_eq!(body.len(), other_body.len());
        let (plan, mut preview) = folder_preview(root.path(), &workspace, &[("d/a.md", body)]);
        assert!(workspace.rename_planned(&plan).unwrap());
        let at = root.path().join("e/d/a.md");
        let identity = || rewrite_pin_hooks::identity(&workspace, "e/d/a.md").unwrap();
        let moved = identity();
        let modified = std::fs::metadata(&at).unwrap().modified().unwrap();
        rewrite_pin_hooks::wait_until_writes_are_stamped_after(&at);
        std::fs::remove_file(&at).unwrap();
        std::fs::write(&at, other_body).unwrap();
        put_back_modified(&at, modified);
        let other = identity();
        let _reuse = rewrite_pin_hooks::reuse(
            &moved,
            &other,
            rewrite_pin_hooks::Reuse {
                node: true,
                changed: true,
            },
        );
        let seen = identity();
        assert!(
            seen.same_node(&moved),
            "the new note is not on the moved node"
        );
        assert_eq!(seen.size(), moved.size(), "the lengths differ");
        assert_eq!(
            seen.modified(),
            moved.modified(),
            "the modification times differ"
        );
        assert_eq!(seen.changed(), moved.changed(), "the change times differ");

        drop(workspace.record_renames(&[&plan]));
        preview.reopen_after_record(&workspace, &[&plan], &never_cancelled);
        let targets = preview.project(&[&plan]);
        assert_eq!(
            pin_at(&targets, "e/d/a.md"),
            None,
            "a file of other bytes was reopened as the moved file's pin"
        );
        assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 0);
        assert_eq!(std::fs::read(&at).unwrap(), other_body);
    }

    /// On the Windows folder path a folder's file over the record bound
    /// takes no record: the preview stands, and once renamed, recorded and
    /// reopened the file's target is left unpinned.
    #[test]
    fn a_folder_descendant_over_the_record_bound_is_refused() {
        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &["d", "e"], &[]);
        std::fs::File::create(root.path().join("d/big.md"))
            .unwrap()
            .set_len(RECOVERY_RECORD_LIMIT + 1)
            .unwrap();
        let plan = workspace
            .plan_rename("d", "e/d", None, &never_cancelled)
            .unwrap();
        let windows = rewrite_pin_hooks::windows_folder_path(&workspace);
        let planned =
            workspace.preview_rewrite(std::slice::from_ref(&plan), &|_| false, &never_cancelled);
        drop(windows);
        assert!(
            planned.is_ok(),
            "a file over the record bound failed the planning: {planned:?}"
        );
        let mut preview = planned.unwrap();
        assert!(workspace.rename_planned(&plan).unwrap());
        drop(workspace.record_renames(&[&plan]));
        preview.reopen_after_record(&workspace, &[&plan], &never_cancelled);
        let targets = preview.project(&[&plan]);
        assert_eq!(
            pin_at(&targets, "e/d/big.md"),
            None,
            "a file over the record bound was reopened as its pin"
        );
    }

    /// A reopen whose cancel answers yes, as at the move's cutoff, refuses
    /// every record and fails nothing: no live pin, and every recorded
    /// target unpinned.
    #[test]
    fn a_reopen_past_its_cutoff_refuses_every_record() {
        let (_cfg, root, workspace) = fixture();
        let (plan, mut preview) = folder_preview(
            root.path(),
            &workspace,
            &[("d/a.md", b"[x](../x.md)\n"), ("d/b.md", b"[x](../x.md)\n")],
        );
        assert!(workspace.rename_planned(&plan).unwrap());
        drop(workspace.record_renames(&[&plan]));
        preview.reopen_after_record(&workspace, &[&plan], &|| true);
        assert_eq!(
            rewrite_pin_hooks::live_pins(&workspace),
            0,
            "a reopen past its cutoff kept a pin"
        );
        assert_eq!(
            identity_rows(&preview.project(&[&plan])),
            [
                ("e/d/a.md".to_string(), false, None),
                ("e/d/b.md".to_string(), false, None),
            ]
        );
    }

    /// The reuse seam answers the moved file's node only once no live pin
    /// holds that node: with the moved file's planning pin held, a note
    /// made at its name after its unlink reads its own node, and once the
    /// preview holding the pin is dropped it reads the moved file's.
    #[test]
    fn the_reuse_seam_waits_for_the_moved_notes_pins_to_go() {
        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &["u"], &[("t.md", b"# T\n")]);
        let plan = workspace
            .plan_rename("t.md", "u/t.md", None, &never_cancelled)
            .unwrap();
        let preview = workspace
            .preview_rewrite(std::slice::from_ref(&plan), &|_| false, &never_cancelled)
            .unwrap();
        assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 1);
        assert!(workspace.rename_planned(&plan).unwrap());
        let identity = || rewrite_pin_hooks::identity(&workspace, "u/t.md").unwrap();
        let moved = identity();
        std::fs::remove_file(root.path().join("u/t.md")).unwrap();
        std::fs::write(root.path().join("u/t.md"), b"# T, again\n").unwrap();
        let other = identity();
        let _reuse = rewrite_pin_hooks::reuse(
            &moved,
            &other,
            rewrite_pin_hooks::Reuse {
                node: true,
                changed: false,
            },
        );
        assert!(
            !identity().same_node(&moved),
            "the seam answered the moved file's node while its pin was live"
        );
        drop(preview);
        assert!(
            identity().same_node(&moved),
            "the seam did not answer the moved file's node once its pin was let go"
        );
    }

    /// A note that did not move, holding a link a recorded rename moved, is
    /// rewritten to the one-call rename's text, keeps its mode on Unix and
    /// answers the stat the workspace then gives; visited again it is
    /// unchanged, its bytes and modification time as the first visit left
    /// them.
    #[test]
    fn a_candidate_with_a_moved_link_is_rewritten_and_then_unchanged() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &[],
            &[
                ("old.md", b"# Old\n"),
                ("src.md", b"see [target](./old.md) for context\n"),
            ],
        );
        let file = root.path().join("src.md");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        let (_, plan) = record_rename(&workspace, "old.md", "new.md");

        let first =
            workspace.rewrite_candidate(&plan, "src.md", workspace.judge_file("src.md").unwrap());
        let RewriteStep::Rewritten(stat) = &first else {
            panic!("{first:?}")
        };
        assert_eq!(*stat, workspace.stat("src.md").unwrap());
        let text = std::fs::read(&file).unwrap();
        assert_eq!(text, b"see [target](./new.md) for context\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o640);
        }
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();

        let again =
            workspace.rewrite_candidate(&plan, "src.md", workspace.judge_file("src.md").unwrap());
        assert!(matches!(again, RewriteStep::Unchanged), "{again:?}");
        assert_eq!(std::fs::read(&file).unwrap(), text);
        assert_eq!(
            std::fs::metadata(&file).unwrap().modified().unwrap(),
            modified
        );
    }

    /// A judged file whose path is not a note is not indexable, though it
    /// holds a link the rename moved, and a note whose bytes are not UTF-8 is
    /// refused as such, though it holds a link the rename moved; nothing
    /// changes.
    #[test]
    fn a_candidate_not_indexable_or_not_utf8_is_refused_untouched() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &[],
            &[
                ("old.md", b"# Old\n"),
                ("image.png", b"see [target](./old.md)\n"),
                ("bad.md", b"see [target](./old.md) \xff\xfe\n"),
            ],
        );
        let (_, plan) = record_rename(&workspace, "old.md", "new.md");
        let tree = tree_below(root.path());

        let image = workspace.rewrite_candidate(
            &plan,
            "image.png",
            workspace.judge_file("image.png").unwrap(),
        );
        assert!(matches!(image, RewriteStep::NotIndexable), "{image:?}");
        let not_text =
            workspace.rewrite_candidate(&plan, "bad.md", workspace.judge_file("bad.md").unwrap());
        assert!(matches!(not_text, RewriteStep::NotUtf8), "{not_text:?}");
        assert_eq!(tree_below(root.path()), tree);
    }

    /// No regular file at a candidate's path cannot be judged, so there is no
    /// judgment to rewrite it by, and nothing is made: no entry and a folder
    /// on the way gone (it is not made) are `NotFound`, a folder at the name
    /// is `not a file: <path>` and, on Unix, a symlink at the name to a note
    /// holding a moved link is `SpecialFile`. On Unix a path through a file
    /// where a folder was is refused with the system's not-a-directory
    /// error, with nothing made.
    #[test]
    fn a_candidate_with_no_regular_file_at_its_name_cannot_be_judged_and_nothing_is_made() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &["dir.md"],
            &[
                ("old.md", b"# Old\n"),
                ("target.md", b"see [o](./old.md)\n"),
                ("f", b"file"),
            ],
        );
        #[cfg(unix)]
        std::os::unix::fs::symlink("target.md", root.path().join("link.md")).unwrap();
        record_rename(&workspace, "old.md", "new.md");
        let tree = tree_below(root.path());

        for path in ["absent.md", "gone/x.md"] {
            let judged = workspace.judge_file(path);
            assert!(
                matches!(judged, Err(ChanError::NotFound(_))),
                "{path}: {judged:?}"
            );
        }
        let folder = workspace.judge_file("dir.md");
        assert!(
            matches!(&folder, Err(ChanError::Io(message)) if message == "not a file: dir.md"),
            "{folder:?}"
        );
        #[cfg(unix)]
        {
            let link = workspace.judge_file("link.md");
            assert!(
                matches!(&link, Err(ChanError::SpecialFile { path, .. })
                    if path == Path::new("link.md")),
                "{link:?}"
            );
            let through_a_file = workspace.judge_file("f/x.md");
            assert!(
                matches!(&through_a_file, Err(ChanError::Io(message))
                    if message == "Not a directory (os error 20)"),
                "{through_a_file:?}"
            );
        }
        assert_eq!(tree_below(root.path()), tree);
    }

    /// On Unix, a note whose folder is renamed away while it is read is
    /// `Missing`: no folder is made at its old path, and the note in the
    /// moved folder keeps its bytes.
    #[cfg(unix)]
    #[test]
    fn a_candidate_whose_folder_is_renamed_away_while_it_is_read_is_missing() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &[],
            &[("old.md", b"# Old\n"), ("a/x.md", b"see [o](../old.md)\n")],
        );
        let (_, plan) = record_rename(&workspace, "old.md", "new.md");
        let (from, to) = (root.path().join("a"), root.path().join("b"));
        let _hook = crate::look_hooks::before_second_stat(&workspace.root().join("a/x.md"), {
            move || std::fs::rename(&from, &to)
        });

        let step =
            workspace.rewrite_candidate(&plan, "a/x.md", workspace.judge_file("a/x.md").unwrap());
        assert!(matches!(step, RewriteStep::Missing), "{step:?}");
        assert!(!root.path().join("a").exists());
        assert_eq!(
            tree_below(&root.path().join("b")),
            std::collections::BTreeMap::from([(
                "x.md".to_string(),
                Some(b"see [o](../old.md)\n".to_vec())
            )])
        );
    }

    /// A note another program writes at the publish point, or writes to
    /// another length while it is read, is `Changed`: the other program's
    /// bytes are kept and no temporary is left in its folder.
    #[test]
    fn a_candidate_another_program_writes_during_its_rewrite_is_changed() {
        let changed = |theirs: &'static str, at_publish: bool| {
            let (_cfg, root, workspace) = fixture();
            plant(
                root.path(),
                &[],
                &[
                    ("old.md", b"# Old\n"),
                    ("notes/src.md", b"see [o](../old.md)\n"),
                ],
            );
            let (_, plan) = record_rename(&workspace, "old.md", "new.md");
            let file = root.path().join("notes/src.md");
            let key = workspace.root().join("notes/src.md");
            let _publish_hook = at_publish.then(|| {
                let file = file.clone();
                crate::judged_publish_hooks::set(&key, move || {
                    std::fs::write(&file, theirs).unwrap();
                })
            });
            let _look_hook = (!at_publish).then(|| {
                let file = file.clone();
                crate::look_hooks::before_second_stat(&key, move || std::fs::write(&file, theirs))
            });

            let judgment = workspace.judge_file("notes/src.md").unwrap();
            let step = workspace.rewrite_candidate(&plan, "notes/src.md", judgment);
            assert!(
                matches!(step, RewriteStep::Changed),
                "at the publish point {at_publish}: {step:?}"
            );
            assert_eq!(
                tree_below(&root.path().join("notes")),
                std::collections::BTreeMap::from([(
                    "src.md".to_string(),
                    Some(theirs.as_bytes().to_vec())
                )]),
                "at the publish point {at_publish}"
            );
        };
        changed("theirs\n", true);
        changed("theirs, longer\n", false);
    }

    /// A note another file takes the name of after its judgment, renamed over
    /// it with the same length and modification time and other bytes that
    /// hold a link the rename moved too, is `Changed`: the step reads and
    /// publishes through the judgment it is given, never a judgment of what
    /// the name holds by then, so the other file keeps its bytes and no
    /// temporary is left in its folder.
    #[test]
    fn a_candidate_whose_name_another_file_takes_after_its_judgment_is_changed() {
        let (_cfg, root, workspace) = fixture();
        let ours: &[u8] = b"see [o](../old.md)\n";
        let theirs: &[u8] = b"SEE [o](../old.md)\n";
        assert_eq!(ours.len(), theirs.len());
        plant(
            root.path(),
            &[],
            &[("old.md", b"# Old\n"), ("notes/src.md", ours)],
        );
        let (_, plan) = record_rename(&workspace, "old.md", "new.md");
        let file = root.path().join("notes/src.md");
        let judgment = workspace.judge_file("notes/src.md").unwrap();
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        let other = root.path().join("notes/other");
        std::fs::write(&other, theirs).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&other)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        std::fs::rename(&other, &file).unwrap();
        let taken = std::fs::metadata(&file).unwrap();
        assert_eq!(
            (taken.len(), taken.modified().unwrap()),
            (ours.len() as u64, modified)
        );

        let step = workspace.rewrite_candidate(&plan, "notes/src.md", judgment);
        assert!(matches!(step, RewriteStep::Changed), "{step:?}");
        assert_eq!(
            tree_below(&root.path().join("notes")),
            std::collections::BTreeMap::from([("src.md".to_string(), Some(theirs.to_vec()))])
        );
    }

    /// A sparse note one byte over the bound a judged read reads, holding
    /// nothing but zeros, is refused by its length before a byte is read and
    /// is `Failed`, and so, on Unix, is a read-only note at the root holding
    /// a moved link, which the stage refuses; each keeps its bytes.
    #[test]
    fn a_candidate_its_read_or_its_stage_refuses_is_failed_with_its_bytes_kept() {
        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &[], &[("old.md", b"# Old\n")]);
        let big = root.path().join("big.md");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(RECOVERY_RECORD_LIMIT + 1)
            .unwrap();
        let (_, plan) = record_rename(&workspace, "old.md", "new.md");
        let marks = |meta: std::fs::Metadata| (meta.len(), meta.modified().unwrap());
        let before = marks(std::fs::metadata(&big).unwrap());

        let sparse =
            workspace.rewrite_candidate(&plan, "big.md", workspace.judge_file("big.md").unwrap());
        let refusal = format!(
            "big.md holds {} bytes, over the {RECOVERY_RECORD_LIMIT} a judged look reads",
            RECOVERY_RECORD_LIMIT + 1
        );
        assert!(
            matches!(&sparse, RewriteStep::Failed(ChanError::Io(message)) if *message == refusal),
            "{sparse:?}"
        );
        assert_eq!(marks(std::fs::metadata(&big).unwrap()), before);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let read_only = root.path().join("ro.md");
            std::fs::write(&read_only, b"see [o](./old.md)\n").unwrap();
            std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o444)).unwrap();
            let step =
                workspace.rewrite_candidate(&plan, "ro.md", workspace.judge_file("ro.md").unwrap());
            assert!(
                matches!(&step, RewriteStep::Failed(ChanError::Io(message))
                    if message == "path is read-only: ro.md"),
                "{step:?}"
            );
            assert_eq!(std::fs::read(&read_only).unwrap(), b"see [o](./old.md)\n");
        }
    }

    /// On Unix, a note whose folder sync fails after its rename is
    /// `Unconfirmed`, and holds the new text.
    #[cfg(unix)]
    #[test]
    fn a_candidate_whose_folder_sync_fails_after_its_rename_is_unconfirmed() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &[],
            &[
                ("old.md", b"# Old\n"),
                ("notes/src.md", b"see [o](../old.md)\n"),
            ],
        );
        let (_, plan) = record_rename(&workspace, "old.md", "new.md");
        let _fault =
            crate::fs_ops::published_dir_sync_faults::fail_next(&root.path().join("notes"))
                .unwrap();

        let step = workspace.rewrite_candidate(
            &plan,
            "notes/src.md",
            workspace.judge_file("notes/src.md").unwrap(),
        );
        assert!(matches!(step, RewriteStep::Unconfirmed(_)), "{step:?}");
        assert_eq!(
            std::fs::read(root.path().join("notes/src.md")).unwrap(),
            b"see [o](../new.md)\n"
        );
    }

    /// On Unix, a note rewritten two folders down syncs its temporary just
    /// before the rename that names it and its own folder just after, and no
    /// directory above that folder.
    #[cfg(unix)]
    #[test]
    fn a_candidate_rewritten_two_folders_down_syncs_its_folder_and_nothing_above() {
        use crate::fs_ops::durability_hooks::{self, Op};
        use std::sync::Mutex;

        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &[],
            &[
                ("old.md", b"# Old\n"),
                ("a/b/src.md", b"see [o](../../old.md)\n"),
            ],
        );
        let (_, plan) = record_rename(&workspace, "old.md", "new.md");
        let judgment = workspace.judge_file("a/b/src.md").unwrap();
        let on = std::thread::current().id();
        let ops = Arc::new(Mutex::new(Vec::new()));
        let observing = durability_hooks::observe({
            let ops = Arc::clone(&ops);
            move |op| {
                if std::thread::current().id() == on {
                    ops.lock().unwrap().push(op.clone());
                }
                Ok(())
            }
        });

        let step = workspace.rewrite_candidate(&plan, "a/b/src.md", judgment);
        drop(observing);
        assert!(matches!(step, RewriteStep::Rewritten(_)), "{step:?}");
        let ops = ops.lock().unwrap().clone();
        let node = |path: &Path| durability_hooks::node(path).unwrap();
        let folder = root.path().join("a/b");
        let at = ops
            .iter()
            .position(|op| matches!(op, Op::Publish { .. }))
            .unwrap_or_else(|| panic!("no publication call among {ops:?}"));
        assert_eq!(
            ops[..at].last(),
            Some(&Op::SyncFile(node(&folder.join("src.md")))),
            "{ops:?}"
        );
        assert_eq!(
            ops[at..].to_vec(),
            vec![
                Op::Publish {
                    dir: node(&folder),
                    leaf: "src.md".into()
                },
                Op::SyncDir(node(&folder)),
            ]
        );
        for above in [root.path().join("a"), root.path().to_path_buf()] {
            assert!(!ops.contains(&Op::SyncDir(node(&above))), "{ops:?}");
        }
    }

    /// The steps in sequence (the plan, the rename, the record, the
    /// candidates, each candidate) leave the names, bytes and rename log the
    /// one-call rename leaves on a twin workspace, and rewrite the notes it
    /// answers as rewritten, for the fixtures of its tests with their
    /// destination folders made first in both twins. A recorded rename whose
    /// candidates were never visited is finished by the next recorded
    /// rename's pass for the notes that link to it, while a note it moved
    /// keeps the relative link it had.
    #[test]
    fn the_steps_in_sequence_leave_what_the_one_call_rename_leaves() {
        type Files = &'static [(&'static str, &'static [u8])];
        type Renames = &'static [(&'static str, &'static str)];
        let fixtures: &[(&str, &[&str], Files, Renames)] = &[
            (
                "an inbound markdown link",
                &[],
                &[
                    ("src.md", b"see [target](./old.md) for context\n"),
                    ("old.md", b"# Old\n"),
                ],
                &[("old.md", "new.md")],
            ),
            (
                "an anchor",
                &[],
                &[
                    ("src.md", b"see [target](./old.md#section-2) for context\n"),
                    ("old.md", b"# Old\n\n## Section 2\n"),
                ],
                &[("old.md", "new.md")],
            ),
            (
                "a wiki link",
                &["archive"],
                &[
                    ("src.md", b"see [[old]] for context\n"),
                    ("old.md", b"# Old\n"),
                ],
                &[("old.md", "archive/old.md")],
            ),
            (
                "an image",
                &["img"],
                &[
                    ("images/cat.png", b"\x89PNG\r\n\x1a\n"),
                    ("src.md", b"![cat](images/cat.png) ok\n"),
                ],
                &[("images/cat.png", "img/cat.png")],
            ),
            (
                "a folder with inbound links",
                &[],
                &[
                    ("A/x.md", b"# X\n"),
                    ("A/y.md", b"# Y\n"),
                    ("src.md", b"links: [x](A/x.md) and [y](A/y.md) end\n"),
                ],
                &[("A", "B")],
            ),
            (
                "a self-referential link in a moved folder",
                &[],
                &[
                    ("A/x.md", b"see [sib](./sib.md)\n"),
                    ("A/sib.md", b"# Sib\n"),
                ],
                &[("A", "B")],
            ),
            (
                "a moved note's link out of its folder",
                &["deep"],
                &[
                    ("A/x.md", b"see [s](../shared/note.md)\n"),
                    ("shared/note.md", b"# Shared\n"),
                ],
                &[("A", "deep/B")],
            ),
            (
                "a chain of renames of one file",
                &[],
                &[("src.md", b"see [a](./a.md) end\n"), ("a.md", b"# A\n")],
                &[("a.md", "b.md"), ("b.md", "c.md")],
            ),
            (
                "a source moved by an earlier rename",
                &["archive"],
                &[
                    ("notes/beta.md", b"# Beta\n"),
                    ("friends/alice.md", b"ref [beta](../notes/beta.md)\n"),
                ],
                &[
                    ("friends/alice.md", "archive/alice-2.md"),
                    ("notes/beta.md", "archive/beta.md"),
                ],
            ),
        ];
        for (name, folders, files, renames) in fixtures {
            let (_cfg, root, workspace) = fixture();
            let (_twin_cfg, twin_root, twin) = fixture();
            for (root, workspace) in [(root.path(), &workspace), (twin_root.path(), &twin)] {
                plant(root, folders, files);
                workspace.reindex(None).unwrap();
            }
            for (from, to) in renames.iter() {
                let (_, plan) = record_rename(&workspace, from, to);
                let candidates = workspace
                    .rewrite_candidates(&plan, &[], &never_cancelled)
                    .unwrap();
                assert!(candidates.complete, "{name}");
                let mut rewritten = Vec::new();
                for path in candidates.paths {
                    let judgment = workspace
                        .judge_file(&path)
                        .unwrap_or_else(|error| panic!("{name}: {path}: {error:?}"));
                    match workspace.rewrite_candidate(&plan, &path, judgment) {
                        RewriteStep::Rewritten(_) => rewritten.push(path),
                        RewriteStep::Unchanged => {}
                        other => panic!("{name}: {path}: {other:?}"),
                    }
                }
                let outcome = twin.rename_with_link_rewrite(from, to).unwrap();
                assert_eq!(rewritten, outcome.rewritten, "{name}: {from} -> {to}");
                assert!(outcome.conflicts.is_empty(), "{name}: {outcome:?}");
            }
            assert_eq!(
                tree_below(root.path()),
                tree_below(twin_root.path()),
                "{name}"
            );
            assert_eq!(
                rename_log_maps(&workspace),
                rename_log_maps(&twin),
                "{name}"
            );
        }

        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &["deep"],
            &[
                ("a.md", b"see [s](shared.md)\n"),
                ("src.md", b"see [a](./a.md) end\n"),
                ("shared.md", b"# Shared\n"),
                ("other.md", b"# Other\n"),
            ],
        );
        workspace.reindex(None).unwrap();
        record_rename(&workspace, "a.md", "deep/a.md");
        let (_, plan) = record_rename(&workspace, "other.md", "other-2.md");
        let candidates = workspace
            .rewrite_candidates(&plan, &[], &never_cancelled)
            .unwrap();
        assert_eq!(candidates.paths, ["other-2.md", "src.md"]);
        let steps: Vec<RewriteStep> = candidates
            .paths
            .iter()
            .map(|path| {
                workspace.rewrite_candidate(&plan, path, workspace.judge_file(path).unwrap())
            })
            .collect();
        assert!(
            matches!(
                steps.as_slice(),
                [RewriteStep::Unchanged, RewriteStep::Rewritten(_)]
            ),
            "{steps:?}"
        );
        assert_eq!(
            std::fs::read(root.path().join("src.md")).unwrap(),
            b"see [a](./deep/a.md) end\n"
        );
        assert_eq!(
            std::fs::read(root.path().join("deep/a.md")).unwrap(),
            b"see [s](shared.md)\n"
        );
    }

    /// Several plans recorded in one call, a file and a folder planned first
    /// and both renamed: every pair of both is in the rename log, in memory
    /// and in its file; the candidates are the notes both moved; and the
    /// rewrite resolves a moved note of each plan from its own old folder.
    #[test]
    fn plans_recorded_in_one_call_log_every_pair_and_rewrite_each_note_from_its_own_folder() {
        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &["dest"],
            &[
                ("a.md", b"see [n](note.md)\n"),
                ("note.md", b"# Note\n"),
                ("src/x.md", b"see [n](../note.md)\n"),
                ("src/sub/y.md", b"see [n](../../note.md)\n"),
            ],
        );
        let file = workspace
            .plan_rename("a.md", "dest/a.md", None, &never_cancelled)
            .unwrap();
        let folder = workspace
            .plan_rename("src", "dest/src", None, &never_cancelled)
            .unwrap();
        assert!(workspace.rename_planned(&file).unwrap());
        assert!(workspace.rename_planned(&folder).unwrap());
        let plan = workspace.record_renames(&[&file, &folder]);

        let pairs: HashMap<String, String> = file
            .renamed()
            .iter()
            .chain(folder.renamed())
            .cloned()
            .collect();
        assert_eq!(pairs.len(), 3, "{pairs:?}");
        assert_eq!(rename_log_maps(&workspace), (pairs.clone(), Some(pairs)));
        let candidates = workspace
            .rewrite_candidates(&plan, &[], &never_cancelled)
            .unwrap();
        assert_eq!(
            candidates,
            RewriteCandidates {
                paths: ["dest/a.md", "dest/src/sub/y.md", "dest/src/x.md"]
                    .map(String::from)
                    .to_vec(),
                complete: true
            }
        );
        for (path, text, rewritten) in [
            ("dest/a.md", "see [n](note.md)\n", "see [n](../note.md)\n"),
            (
                "dest/src/x.md",
                "see [n](../note.md)\n",
                "see [n](../../note.md)\n",
            ),
            (
                "dest/src/sub/y.md",
                "see [n](../../note.md)\n",
                "see [n](../../../note.md)\n",
            ),
        ] {
            assert_eq!(
                plan.rewrite(path, text).as_deref(),
                Some(rewritten),
                "{path}"
            );
        }
    }

    /// A note of exactly the text write budget, holding a link the rewrite
    /// lengthens, is `Failed` with the budget's refusal, which the
    /// publication's gates make before anything is published: its bytes are
    /// kept and no temporary is left in its folder.
    #[test]
    fn a_candidate_whose_new_text_passes_its_write_budget_is_failed_untouched() {
        let (_cfg, root, workspace) = fixture();
        let head = "see [o](../old.md)\n\n";
        let size = usize::try_from(TEXT_WRITE_LIMIT).unwrap();
        let body = format!("{head}{}\n", "x".repeat(size - head.len() - 1));
        assert_eq!(body.len(), size);
        plant(
            root.path(),
            &[],
            &[("old.md", b"# Old\n"), ("notes/big.md", body.as_bytes())],
        );
        let (_, plan) = record_rename(&workspace, "old.md", "a-much-longer-name.md");

        let step = workspace.rewrite_candidate(
            &plan,
            "notes/big.md",
            workspace.judge_file("notes/big.md").unwrap(),
        );
        assert!(
            matches!(&step, RewriteStep::Failed(ChanError::WriteTooLarge { .. })),
            "{step:?}"
        );
        assert!(
            tree_below(&root.path().join("notes"))
                == std::collections::BTreeMap::from([(
                    "big.md".to_string(),
                    Some(body.into_bytes())
                )]),
            "the note changed or a temporary is left beside it"
        );
    }

    /// The candidates of a plan with more keys than one graph query holds
    /// ask `cancelled` before each query: twice for a little over 500 keys,
    /// and a yes at the second asking ends them as `Cancelled`; a graph that
    /// cannot be read ends the asking at its first query, the answer not
    /// complete.
    #[test]
    fn the_candidates_of_more_keys_than_one_query_holds_are_asked_in_batches() {
        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &[], &[("a.md", b"# A\n")]);
        workspace
            .rename_log
            .lock()
            .unwrap()
            .extend((0..251).map(|i| (format!("old-{i}.md"), format!("new-{i}.md"))));
        // 252 `.md` pairs once this rename is recorded, each with its stem:
        // 504 keys, two queries.
        let (_, plan) = record_rename(&workspace, "a.md", "b.md");
        let asked = std::cell::Cell::new(0);
        let counting = || {
            asked.set(asked.get() + 1);
            false
        };

        let candidates = workspace.rewrite_candidates(&plan, &[], &counting).unwrap();
        assert_eq!((asked.get(), candidates.complete), (2, true));

        asked.set(0);
        let cancelled = workspace.rewrite_candidates(&plan, &[], &|| {
            asked.set(asked.get() + 1);
            asked.get() == 2
        });
        assert!(
            matches!(cancelled, Err(ChanError::Cancelled)),
            "{cancelled:?}"
        );
        assert_eq!(asked.get(), 2);

        let graph = rusqlite::Connection::open(&workspace.paths.graph_db).unwrap();
        graph.execute("DROP TABLE edges", []).unwrap();
        drop(graph);
        asked.set(0);
        let unreadable = workspace.rewrite_candidates(&plan, &[], &counting).unwrap();
        assert_eq!((asked.get(), unreadable.complete), (1, false));
    }

    /// On Unix, nothing is staged before the step knows it will write: a
    /// read-only note (by its mode bits, whoever asks) with no link the
    /// rename moved is `Unchanged`, and a read-only note whose bytes are not
    /// UTF-8 is `NotUtf8`, where a stage would have refused each as
    /// read-only.
    #[cfg(unix)]
    #[test]
    fn a_read_only_candidate_with_nothing_to_write_is_answered_before_any_stage() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_cfg, root, workspace) = fixture();
        plant(
            root.path(),
            &[],
            &[
                ("old.md", b"# Old\n"),
                ("plain.md", b"see [x](./other.md)\n"),
                ("bad.md", b"see [o](./old.md) \xff\n"),
            ],
        );
        for name in ["plain.md", "bad.md"] {
            std::fs::set_permissions(
                root.path().join(name),
                std::fs::Permissions::from_mode(0o444),
            )
            .unwrap();
        }
        let (_, plan) = record_rename(&workspace, "old.md", "new.md");
        let tree = tree_below(root.path());

        let plain = workspace.rewrite_candidate(
            &plan,
            "plain.md",
            workspace.judge_file("plain.md").unwrap(),
        );
        assert!(matches!(plain, RewriteStep::Unchanged), "{plain:?}");
        let bad =
            workspace.rewrite_candidate(&plan, "bad.md", workspace.judge_file("bad.md").unwrap());
        assert!(matches!(bad, RewriteStep::NotUtf8), "{bad:?}");
        assert_eq!(tree_below(root.path()), tree);
    }

    /// The record when its log cannot be locked cleanly or written: after a
    /// thread panicked while it held the rename log's mutex, a record does
    /// not panic, and the log, read past the poison, holds its pair; with
    /// `rename_log.json` made a folder, so that the persist fails, a record
    /// answers its plan and the log in memory holds its pair.
    #[test]
    fn a_record_survives_a_poisoned_log_and_a_failed_persist() {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let pair = HashMap::from([("a.md".to_string(), "b.md".to_string())]);

        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &[], &[("a.md", b"# A\n")]);
        let poisoner = std::thread::spawn({
            let workspace = Arc::clone(&workspace);
            move || {
                let _held = workspace.rename_log.lock().unwrap();
                panic!("a panic while the rename log is held");
            }
        });
        assert!(poisoner.join().is_err());
        assert!(workspace.rename_log.is_poisoned());
        let recorded = catch_unwind(AssertUnwindSafe(|| {
            record_rename(&workspace, "a.md", "b.md")
        }));
        assert!(recorded.is_ok(), "the record panicked on a poisoned log");
        let log = workspace
            .rename_log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(log, pair);

        let (_cfg, root, workspace) = fixture();
        plant(root.path(), &[], &[("a.md", b"# A\n")]);
        let log_file = workspace.paths.graph_dir.join(RENAME_LOG_FILE);
        std::fs::create_dir_all(&log_file).unwrap();
        let recorded = catch_unwind(AssertUnwindSafe(|| {
            record_rename(&workspace, "a.md", "b.md")
        }));
        let Ok((_, plan)) = recorded else {
            panic!("the record panicked on a failed persist")
        };
        assert!(log_file.is_dir());
        assert_eq!(
            plan.rewrite("src.md", "see [a](./a.md)\n").as_deref(),
            Some("see [a](./b.md)\n")
        );
        assert_eq!(*workspace.rename_log.lock().unwrap(), pair);
    }

    #[test]
    fn drafts_reject_traversal_and_existing() {
        // Name validation + collision detection.
        let (_cfg, _root, workspace) = fixture();
        assert!(workspace.create_draft_dir("").is_err());
        assert!(workspace.create_draft_dir("..").is_err());
        assert!(workspace.create_draft_dir("a/b").is_err());

        workspace.create_draft_dir("untitled-1").unwrap();
        assert!(workspace.create_draft_dir("untitled-1").is_err());
    }

    #[test]
    fn graph_mentions_aggregates_unique_handles_by_count() {
        // graph::mentions() enumerates unique
        // `@@<Name>` mention edges, sorted by count desc + label
        // asc (mirrors tags() shape). Consumed by chan-server's
        // /api/mentions for editor mention-completion.
        let (_cfg, root, workspace) = fixture();
        // 3 files: 2 mention @@Bob, 1 mentions @@Alice
        // + @@Bob, so @@Bob count = 3, @@Alice = 1. The
        // higher-count handle sorts LAST alphabetically, so the
        // expected order proves count-desc dominates label-asc.
        workspace
            .write_text("notes/a.md", "Met @@Bob today.\n")
            .unwrap();
        workspace
            .write_text("notes/b.md", "Discussed with @@Bob.\n")
            .unwrap();
        workspace
            .write_text("notes/c.md", "@@Alice and @@Bob synced on the design.\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        assert!(root.path().join("notes/a.md").is_file());

        let graph = workspace.graph().unwrap();
        let mentions = graph.mentions().unwrap();
        // The bare names (no `@@` sigil) come back in count-desc
        // + label-asc order. Bob = 3 > Alice = 1.
        assert_eq!(mentions.len(), 2, "got {mentions:?}");
        assert_eq!(mentions[0].name, "Bob");
        assert_eq!(mentions[0].count, 3);
        assert_eq!(mentions[1].name, "Alice");
        assert_eq!(mentions[1].count, 1);
    }

    #[test]
    fn reindex_excludes_sidecar_drafts_and_indexes_legacy_user_files() {
        let (_cfg, root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        std::fs::write(
            workspace.drafts_dir().join("untitled-1").join("draft.md"),
            "# hello\nsidecar-only-marker here\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.path().join(".Drafts/old")).unwrap();
        std::fs::write(
            root.path().join(".Drafts/old/draft.md"),
            "# old user text\nlegacy-user-marker here\n",
        )
        .unwrap();

        workspace.reindex(None).unwrap();

        let opts = crate::workspace::SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        let hits = workspace.search("sidecar-only-marker", &opts).unwrap();
        assert!(
            hits.hits.is_empty(),
            "boot walk indexed sidecar draft content: {:?}",
            hits.hits
        );
        let hits = workspace.search("legacy-user-marker", &opts).unwrap();
        assert!(hits.hits.iter().any(|h| h.path == ".Drafts/old/draft.md"));

        let graph = workspace.graph().unwrap();
        let files = graph.files().unwrap();
        assert!(!files.iter().any(|p| p.contains("untitled-1/draft.md")));
        assert!(files.iter().any(|p| p == ".Drafts/old/draft.md"));
    }

    #[test]
    fn stat_routes_in_root_drafts_paths_through_root_handle() {
        // Drafts are in-root files, so stat on `.Drafts/...` resolves
        // through the workspace-root handle like any other path.
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        workspace
            .write_text(".Drafts/untitled-1/draft.md", "# hello\n")
            .unwrap();

        // Stat the drafts directory.
        let root_stat = workspace.stat(".Drafts").unwrap();
        assert!(root_stat.is_dir, "drafts root should stat as is_dir");

        let dir_stat = workspace.stat(".Drafts/untitled-1").unwrap();
        assert!(dir_stat.is_dir, "draft directory should stat as is_dir");

        // Stat a file inside the draft directory.
        let file_stat = workspace.stat(".Drafts/untitled-1/draft.md").unwrap();
        assert!(!file_stat.is_dir);
        // "# hello\n" is 8 bytes.
        assert_eq!(file_stat.size, 8);

        // Workspace-root path continues to route through the workspace
        // handle (regression check).
        workspace.write_text("notes/intro.md", "hello\n").unwrap();
        let workspace_stat = workspace.stat("notes/intro.md").unwrap();
        assert!(!workspace_stat.is_dir);
        assert_eq!(workspace_stat.size, 6);
    }

    #[test]
    fn physical_path_resolution_maps_in_root_drafts() {
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        workspace
            .write_text(".Drafts/untitled-1/draft.md", "# hello\n")
            .unwrap();
        workspace.write_text("notes/intro.md", "# intro\n").unwrap();

        let root_canon = workspace.root().canonicalize().unwrap();
        assert_eq!(workspace.resolve_physical_path("").unwrap(), root_canon);
        // Drafts resolve under the root like any other in-tree path.
        assert_eq!(
            workspace.resolve_physical_path(".Drafts").unwrap(),
            root_canon.join(".Drafts")
        );
        assert_eq!(
            workspace
                .resolve_physical_dir(".Drafts/untitled-1")
                .unwrap(),
            root_canon.join(".Drafts").join("untitled-1")
        );
        assert_eq!(
            workspace
                .physical_path_to_virtual(&root_canon.join(".Drafts").join("untitled-1"))
                .unwrap(),
            ".Drafts/untitled-1"
        );
        assert_eq!(
            workspace
                .physical_path_to_virtual(&workspace.root().join("notes"))
                .unwrap(),
            "notes"
        );
    }

    #[test]
    fn list_routes_legacy_dot_drafts_through_root_handle() {
        let (_cfg, root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        workspace.create_draft_dir("untitled-2").unwrap();
        std::fs::create_dir_all(root.path().join(".Drafts/untitled-1")).unwrap();
        std::fs::create_dir_all(root.path().join(".Drafts/untitled-2")).unwrap();
        workspace
            .write_text(".Drafts/untitled-1/draft.md", "# hello\n")
            .unwrap();
        std::fs::write(
            root.path().join(".Drafts/untitled-1/pasted.png"),
            b"\x89PNG\r\n",
        )
        .unwrap();

        // List the drafts directory via ".Drafts/".
        let drafts_root_listing = workspace.list(".Drafts/").unwrap();
        let mut names: Vec<String> = drafts_root_listing.iter().map(|e| e.name.clone()).collect();
        names.sort();
        assert_eq!(names, ["untitled-1", "untitled-2"]);

        // Same via bare ".Drafts" (no trailing slash).
        let bare = workspace.list(".Drafts").unwrap();
        assert_eq!(bare.len(), 2);

        // List inside a draft directory.
        let inside = workspace.list(".Drafts/untitled-1").unwrap();
        let mut leaves: Vec<String> = inside.iter().map(|e| e.name.clone()).collect();
        leaves.sort();
        assert_eq!(leaves, ["draft.md", "pasted.png"]);

        // Workspace-root list: backward-compat regression check.
        workspace.write_text("notes/intro.md", "# intro\n").unwrap();
        let workspace_root_listing = workspace.list("notes").unwrap();
        let workspace_leaves: Vec<&str> = workspace_root_listing
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(workspace_leaves, ["intro.md"]);
        assert!(root.path().join("notes/intro.md").is_file());
    }

    #[test]
    fn list_drafts_empty_when_no_drafts() {
        // Drafts are created lazily: a fresh workspace has no `.Drafts`
        // directory at all, so `list_drafts()` (the draft enumeration
        // API) returns empty and the directory is absent on disk.
        let (_cfg, _root, workspace) = fixture();
        assert!(workspace.list_drafts().unwrap().is_empty());
        assert!(!workspace.drafts_dir().exists());
    }

    #[test]
    fn in_root_draft_path_read_write_roundtrip() {
        // A `.Drafts/<name>/<file>` rel reads/writes through the same
        // path machinery as any in-root file, so the editor's autosave
        // path can target drafts without API branching.
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();

        let rel = ".Drafts/untitled-1/draft.md";
        workspace
            .write_text(rel, "# hello from a draft\n")
            .expect("write_text should land in the in-root drafts dir");
        let content = workspace
            .read_text(rel)
            .expect("read_text should read back the in-root draft");
        assert_eq!(content, "# hello from a draft\n");
    }

    #[test]
    fn in_root_draft_path_write_text_atomic() {
        // Atomic-write parity: overwriting an existing draft file via
        // write_text replaces atomically, same as any in-root file.
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        let rel = ".Drafts/untitled-1/draft.md";
        workspace.write_text(rel, "v1").unwrap();
        workspace.write_text(rel, "v2").unwrap();
        let content = workspace.read_text(rel).unwrap();
        assert_eq!(content, "v2");
    }

    #[test]
    fn drafts_dir_itself_is_not_a_valid_file_target() {
        // The drafts directory itself is a directory, not a file, so
        // read/write against it fails like any directory path.
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        assert!(workspace.read_text(".Drafts/").is_err());
        assert!(workspace.write_text(".Drafts/", "anything").is_err());
    }

    #[test]
    fn non_draft_paths_land_outside_drafts_dir() {
        // Regression check: paths outside `.Drafts/` continue to route
        // through the workspace-root handle and land under the root,
        // not inside the drafts dir.
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("notes/intro.md", "# intro\n").unwrap();
        assert_eq!(workspace.read_text("notes/intro.md").unwrap(), "# intro\n");
        assert!(root.path().join("notes/intro.md").is_file());
        assert!(!workspace.drafts_dir().join("notes").exists());
    }

    #[test]
    fn screensaver_primitives_round_trip_and_default_correctly() {
        // The 6 Workspace::screensaver_* methods round-trip
        // through IndexConfig + atomic write. Defaults: enabled
        // false, timeout 300, pin_hash None.
        let (_cfg, _root, workspace) = fixture();

        // Defaults.
        assert!(!workspace.screensaver_enabled().unwrap());
        assert_eq!(workspace.screensaver_timeout_secs().unwrap(), 300);
        assert_eq!(
            workspace.screensaver_theme().unwrap(),
            ScreensaverTheme::Plain
        );
        assert!(workspace.screensaver_pin_hash().unwrap().is_none());

        // Flip enabled.
        workspace.set_screensaver_enabled(true).unwrap();
        assert!(workspace.screensaver_enabled().unwrap());

        // Update timeout.
        workspace.set_screensaver_timeout_secs(60).unwrap();
        assert_eq!(workspace.screensaver_timeout_secs().unwrap(), 60);

        // Update theme.
        workspace
            .set_screensaver_theme(ScreensaverTheme::Matrix)
            .unwrap();
        assert_eq!(
            workspace.screensaver_theme().unwrap(),
            ScreensaverTheme::Matrix
        );

        // Set PIN.
        let pin_bytes = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x42];
        workspace
            .set_screensaver_pin_hash(Some(pin_bytes.clone()))
            .unwrap();
        assert_eq!(workspace.screensaver_pin_hash().unwrap(), Some(pin_bytes));

        // Clear PIN (None).
        workspace.set_screensaver_pin_hash(None).unwrap();
        assert!(workspace.screensaver_pin_hash().unwrap().is_none());

        // Idempotent re-set (same value).
        workspace.set_screensaver_enabled(true).unwrap();
        workspace.set_screensaver_timeout_secs(60).unwrap();
        workspace
            .set_screensaver_theme(ScreensaverTheme::Matrix)
            .unwrap();
        workspace.set_screensaver_pin_hash(None).unwrap();
    }

    mod dashboard_concurrency {
        use super::*;

        fn run_concurrent_dashboard_updates(
            first: fn(&mut DashboardConfig),
            second: fn(&mut DashboardConfig),
        ) -> DashboardConfig {
            let (_cfg, _root, workspace) = fixture();
            let (first_loaded_tx, first_loaded_rx) = std::sync::mpsc::sync_channel(1);
            let (release_first_tx, release_first_rx) = std::sync::mpsc::sync_channel(1);
            let first_workspace = Arc::clone(&workspace);
            let first_thread = std::thread::spawn(move || {
                first_workspace
                    .update_dashboard(|config| {
                        first_loaded_tx.send(()).unwrap();
                        release_first_rx.recv().unwrap();
                        first(config);
                        true
                    })
                    .unwrap();
            });
            first_loaded_rx.recv().unwrap();

            let (second_loaded_tx, second_loaded_rx) = std::sync::mpsc::sync_channel(1);
            let second_workspace = Arc::clone(&workspace);
            let second_thread = std::thread::spawn(move || {
                second_workspace
                    .update_dashboard(|config| {
                        second_loaded_tx.send(()).unwrap();
                        second(config);
                        true
                    })
                    .unwrap();
            });

            match second_loaded_rx.recv_timeout(std::time::Duration::from_secs(1)) {
                Ok(()) => {
                    second_thread.join().unwrap();
                    release_first_tx.send(()).unwrap();
                    first_thread.join().unwrap();
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    release_first_tx.send(()).unwrap();
                    first_thread.join().unwrap();
                    second_thread.join().unwrap();
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("second dashboard update disconnected before mutation")
                }
            }

            workspace.dashboard_snapshot().unwrap()
        }

        #[test]
        fn concurrent_semantic_and_screensaver_updates_both_survive() {
            let config = run_concurrent_dashboard_updates(
                |config| config.semantic_enabled = true,
                |config| config.screensaver_enabled = true,
            );

            assert!(config.semantic_enabled);
            assert!(config.screensaver_enabled);
        }

        #[test]
        fn concurrent_reports_and_pin_updates_both_survive() {
            let config = run_concurrent_dashboard_updates(
                |config| config.reports_enabled = false,
                |config| config.screensaver_pin_hash = Some(vec![1, 2, 3, 4]),
            );

            assert!(!config.reports_enabled);
            assert_eq!(config.screensaver_pin_hash, Some(vec![1, 2, 3, 4]));
        }

        #[test]
        fn concurrent_dashboard_same_field_follows_serial_completion_order() {
            let config = run_concurrent_dashboard_updates(
                |config| config.screensaver_enabled = true,
                |config| config.screensaver_enabled = false,
            );

            assert!(!config.screensaver_enabled);
        }
    }

    #[test]
    fn dashboard_multi_field_screensaver_update_saves_once() {
        let (_cfg, _root, workspace) = fixture();
        dashboard::reset_test_save_probe(&workspace.paths.root);

        let config = workspace
            .update_screensaver(Some(true), Some(60), Some(ScreensaverTheme::Matrix))
            .unwrap();

        assert!(config.screensaver_enabled);
        assert_eq!(config.screensaver_timeout_secs, 60);
        assert_eq!(config.screensaver_theme, ScreensaverTheme::Matrix);
        assert_eq!(dashboard::test_save_calls(&workspace.paths.root), 1);
    }

    #[test]
    fn dashboard_malformed_toml_is_not_overwritten() {
        let (_cfg, _root, workspace) = fixture();
        let path = dashboard::config_path(&workspace.paths.root);
        let malformed = "screensaver_enabled = [\n";
        std::fs::write(&path, malformed).unwrap();

        let error = workspace
            .update_screensaver(Some(true), None, None)
            .unwrap_err();

        assert!(matches!(error, ChanError::ConfigDecode { .. }));
        assert_eq!(std::fs::read_to_string(path).unwrap(), malformed);
    }

    #[test]
    fn dashboard_injected_save_failure_preserves_prior_file() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .update_screensaver(Some(true), Some(60), None)
            .unwrap();
        let before = workspace.dashboard_snapshot().unwrap();
        dashboard::reset_test_save_probe(&workspace.paths.root);
        dashboard::inject_test_save_failure(&workspace.paths.root);

        let error = workspace
            .update_screensaver(None, Some(120), None)
            .unwrap_err();

        assert!(error
            .to_string()
            .contains("injected dashboard save failure"));
        assert_eq!(workspace.dashboard_snapshot().unwrap(), before);
        assert_eq!(dashboard::test_save_calls(&workspace.paths.root), 1);
    }

    #[test]
    fn semantic_model_setter_rejects_unknown_and_preserves_bm25() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("note.md", "alpha beta\n").unwrap();
        workspace.reindex(None).unwrap();
        let opts = SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert_eq!(workspace.search("alpha", &opts).unwrap().hits.len(), 1);

        let embeddings_dir = workspace.paths.index.join("embeddings");
        std::fs::create_dir_all(&embeddings_dir).unwrap();
        std::fs::write(embeddings_dir.join("stale.bin"), b"stale").unwrap();

        let before = workspace.semantic_model().unwrap();
        let err = workspace.set_semantic_model("not-a-model").unwrap_err();
        assert!(
            err.to_string().contains("unknown embedding model"),
            "unexpected error: {err}",
        );
        assert_eq!(workspace.semantic_model().unwrap(), before);

        workspace
            .set_semantic_model("BAAI/bge-base-en-v1.5")
            .unwrap();
        assert_eq!(workspace.semantic_model().unwrap(), "BAAI/bge-base-en-v1.5");
        assert!(
            !embeddings_dir.join("stale.bin").exists(),
            "switching models must clear stale embeddings",
        );
        assert_eq!(workspace.search("alpha", &opts).unwrap().hits.len(), 1);
    }

    #[test]
    fn reindex_disabled_writes_no_vectors_but_indexes_bm25() {
        // A workspace with semantic search OFF (the default) must never embed
        // on reindex: BM25 is populated and searchable, the vector count stays
        // zero. This is the opt-out guarantee: a cached model on disk is not a
        // reason to index.
        let (_cfg, _root, workspace) = fixture();
        assert!(
            !workspace.semantic_enabled().unwrap(),
            "a new workspace defaults to semantic OFF",
        );
        workspace
            .write_text("note.md", "alpha beta gamma\n")
            .unwrap();
        workspace.reindex(None).unwrap();

        let stats = workspace.index_stats().unwrap();
        assert!(stats.indexed_docs > 0, "BM25 must be populated");
        assert_eq!(
            stats.indexed_vectors, 0,
            "semantic off must produce zero vectors",
        );
        let opts = SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert_eq!(workspace.search("alpha", &opts).unwrap().hits.len(), 1);
    }

    #[test]
    fn per_file_index_disabled_writes_no_vectors() {
        // The incremental per-file path honours the same opt-out: a save while
        // semantic is off writes BM25 only, no vector shard.
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("note.md", "alpha beta\n").unwrap();
        workspace.index_file("note.md").unwrap();
        assert_eq!(
            workspace.index_stats().unwrap().indexed_vectors,
            0,
            "per-file save with semantic off must not embed",
        );
        let opts = SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert_eq!(workspace.search("alpha", &opts).unwrap().hits.len(), 1);
    }

    #[test]
    fn disabling_semantic_bins_the_vector_store() {
        // Toggling semantic OFF is destructive: it wipes the vector store so a
        // later re-enable rebuilds from scratch, while BM25 is preserved.
        // A planted shard exposes the wipe. No embedder loads because the
        // test never indexes while semantic search is on.
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("note.md", "alpha beta\n").unwrap();
        workspace.reindex(None).unwrap();
        workspace.set_semantic_enabled(true).unwrap();
        assert!(workspace.semantic_enabled().unwrap());

        // Stand in for real embeddings: drop a shard file the wipe must remove.
        let embeddings_dir = workspace.paths.index.join("embeddings");
        std::fs::create_dir_all(&embeddings_dir).unwrap();
        std::fs::write(embeddings_dir.join("stale.bin"), b"stale").unwrap();

        workspace.set_semantic_enabled(false).unwrap();
        assert!(!workspace.semantic_enabled().unwrap());
        assert!(
            !embeddings_dir.join("stale.bin").exists(),
            "disabling semantic must bin the vector store",
        );

        // BM25 survives the wipe.
        let opts = SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert_eq!(workspace.search("alpha", &opts).unwrap().hits.len(), 1);

        // Re-enabling flips the flag back (non-destructive; the server's
        // indexer rebuilds the vectors from scratch).
        workspace.set_semantic_enabled(true).unwrap();
        assert!(workspace.semantic_enabled().unwrap());
    }

    #[test]
    fn selected_file_does_not_initialize_the_report_and_disable_retires_its_writer() {
        let (_cfg, root, workspace) = fixture();
        await_recovery_ready(&workspace);
        let file = root.path().join("main.rs");
        std::fs::write(&file, "fn hello() {}\n").unwrap();
        std::fs::create_dir(root.path().join("node_modules")).unwrap();
        std::fs::write(root.path().join("node_modules/a.js"), "const a = 1;\n").unwrap();
        assert!(workspace
            .file_report("node_modules/a.js")
            .unwrap()
            .is_none());
        assert!(workspace.file_report("missing.rs").unwrap().is_none());
        let stats = workspace.file_report("main.rs").unwrap().unwrap();
        assert_eq!(stats.language, "Rust");
        assert_eq!(stats.code, 1);
        assert!(workspace.ready_report().is_none());
        let old = workspace.report_state().unwrap();
        assert_eq!(old.language_page("Rust", "", 0, 10), vec![stats]);
        workspace.set_reports_enabled(false).unwrap();
        assert!(!workspace.report_ready());
        assert!(workspace.file_report("main.rs").unwrap().is_none());
        assert!(workspace.report_if_available().unwrap().is_none());
        drop(old);
        assert!(!workspace.paths.report.exists());
        std::fs::write(file, "fn hello() {}\nfn there() {}\n").unwrap();
        workspace.set_reports_enabled(true).unwrap();
        assert_eq!(workspace.report().unwrap().files[0].code, 2);
    }

    #[test]
    fn concurrent_cold_report_readers_share_one_walk_and_one_writer() {
        let (_cfg, root, workspace) = fixture();
        await_recovery_ready(&workspace);
        for i in 0..64 {
            std::fs::write(root.path().join(format!("a{i}.rs")), "fn f() {}\n").unwrap();
        }
        let walks = || {
            listing_limit_test_hooks::walks_built(&workspace)
                .get("")
                .copied()
                .unwrap_or_default()
        };
        let before = walks();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        workspace.report_state().unwrap()
                    })
                })
                .collect();
            for reader in readers {
                let report = reader.join().unwrap();
                assert!(Arc::ptr_eq(&report, &workspace.report.get().unwrap()));
            }
        });
        assert_eq!(walks(), before + 1);
        assert_eq!(workspace.report_progress(), (64, 64));
    }

    #[test]
    fn reports_enabled_defaults_true_round_trips_and_boot_kicks_off_initial_scan() {
        // Workspace::reports_enabled defaults
        // TRUE for a new workspace (reports on by default); boot kicks off the
        // initial scan when the flag is on so the first `Workspace::report()`
        // consumer sees populated data; set_reports_enabled round-trips the
        // flag; disable drops the persisted jsonl.
        let (_cfg, _root, workspace) = fixture();
        assert!(
            workspace.reports_enabled().unwrap(),
            "a new workspace defaults to reports ON"
        );

        // On by default, so boot kicks the initial scan. boot() is idempotent.
        workspace.boot().unwrap();
        workspace.boot().unwrap(); // re-call no-op
                                   // Confirm the report state was initialized (the persisted
                                   // jsonl now exists after boot's initial scan + flush). The
                                   // writer thread flushes async, so give it a small window.
        for _ in 0..50 {
            if workspace.paths().report.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        // Disable drops the persisted jsonl + round-trips the flag off.
        workspace.set_reports_enabled(false).unwrap();
        assert!(!workspace.reports_enabled().unwrap());
        assert!(
            !workspace.paths().report.exists(),
            "disable should drop the persisted report.jsonl"
        );

        // Re-enable round-trips back on.
        workspace.set_reports_enabled(true).unwrap();
        assert!(workspace.reports_enabled().unwrap());
    }

    #[test]
    fn excluded_dirs_additions_union_with_the_global_baseline() {
        // Per-workspace blocklist additions union
        // with the global baseline; the effective set drives the reindex walk.
        let (_cfg, _root, workspace) = fixture();
        // Fresh workspace: no additions; effective == the global baseline.
        assert!(workspace.excluded_dirs().unwrap().is_empty());
        let base = workspace.global_excluded_dirs();
        assert_eq!(workspace.effective_excluded_dirs().unwrap(), base);

        // Add a per-workspace dir: persisted, and effective = base + addition.
        workspace
            .set_excluded_dirs(vec!["vendor".to_string()])
            .unwrap();
        assert_eq!(
            workspace.excluded_dirs().unwrap(),
            vec!["vendor".to_string()]
        );
        let eff = workspace.effective_excluded_dirs().unwrap();
        assert!(eff.contains(&"vendor".to_string()), "addition in effective");
        for b in &base {
            assert!(eff.contains(b), "baseline {b} preserved in effective");
        }

        // Round-trips back to empty (clearing the additions).
        workspace.set_excluded_dirs(vec![]).unwrap();
        assert!(workspace.excluded_dirs().unwrap().is_empty());
        assert_eq!(workspace.effective_excluded_dirs().unwrap(), base);
    }

    #[test]
    fn boot_is_noop_when_features_disabled() {
        // boot() with both feature flags off is a
        // pure no-op. No report scan kicked off; no eager
        // initialization that would slow down chan-server startup
        // on a lean workspace. Reports default ON, so
        // explicitly turn it off to exercise the both-off no-op path.
        let (_cfg, _root, workspace) = fixture();
        workspace.set_reports_enabled(false).unwrap();
        assert!(!workspace.semantic_enabled().unwrap());
        assert!(!workspace.reports_enabled().unwrap());
        workspace.boot().unwrap();
        // No-op: report jsonl never created since reports_enabled
        // stayed false.
        assert!(!workspace.paths().report.exists());
    }

    #[test]
    fn next_untitled_draft_name_counts_up_through_gaps() {
        // Smallest-unused-N picker. First call
        // returns bare `untitled`. After `untitled` exists the
        // picker returns `untitled-1`, then `untitled-2`, etc.
        // Gaps in the existing-set ARE filled (smallest unused,
        // not always last+1) -- the caller of create_draft_dir is
        // free to skip-number names by hand.
        let (_cfg, _root, workspace) = fixture();
        assert_eq!(workspace.next_untitled_draft_name().unwrap(), "untitled");
        workspace.create_draft_dir("untitled").unwrap();
        assert_eq!(workspace.next_untitled_draft_name().unwrap(), "untitled-1");
        workspace.create_draft_dir("untitled-1").unwrap();
        workspace.create_draft_dir("untitled-3").unwrap();
        // Gap: untitled-2 free → that's the next pick.
        assert_eq!(workspace.next_untitled_draft_name().unwrap(), "untitled-2");
    }

    #[test]
    fn in_root_draft_path_write_text_if_unchanged() {
        // Optimistic-concurrency parity: in-root draft edits get the
        // same WriteConflict semantics as any other in-root edit.
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        let rel = ".Drafts/untitled-1/draft.md";
        // First write: file doesn't exist; expected_mtime=None
        // succeeds.
        workspace
            .write_text_if_unchanged(rel, None, None, "v1")
            .unwrap();
        let (_, stat) = workspace.read_text_with_stat(rel).unwrap();
        // Stale-mtime write: rejected.
        let err = workspace
            .write_text_if_unchanged(rel, Some(stat.mtime_ns.unwrap_or(0) + 1), None, "v2")
            .unwrap_err();
        assert!(matches!(err, ChanError::WriteConflict { .. }));
        // Current-mtime write: accepted.
        workspace
            .write_text_if_unchanged(rel, stat.mtime_ns, None, "v2")
            .unwrap();
        assert_eq!(workspace.read_text(rel).unwrap(), "v2");
    }

    #[test]
    fn drafts_promote_rejects_when_target_exists() {
        // promote_draft refuses to clobber an existing workspace-root
        // file/directory. The draft remains in place for the caller to
        // retry under a different target.
        let (_cfg, root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        workspace
            .write_text(".Drafts/untitled-1/draft.md", "# draft\n")
            .unwrap();
        workspace
            .write_bytes(".Drafts/untitled-1/pasted.png", &[1, 2, 3])
            .unwrap();
        workspace.write_text("untitled-1/sentinel.md", "x").unwrap();
        workspace
            .write_text("untitled-1/draft.md", "existing")
            .unwrap();
        assert!(workspace.promote_draft("untitled-1", "untitled-1").is_err());
        // Draft still exists; nothing in the workspace's untitled-1
        // dir was disturbed.
        assert!(workspace.drafts_dir().join("untitled-1").is_dir());
        assert!(root.path().join("untitled-1").join("sentinel.md").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn remove_rejects_unix_socket() {
        use std::os::unix::net::UnixListener;
        let (_cfg, root, workspace) = fixture();
        let _l = UnixListener::bind(root.path().join("s")).unwrap();
        let err = workspace.remove("s").unwrap_err();
        assert!(matches!(err, ChanError::SpecialFile { .. }));
        // Socket survives the rejected remove.
        assert!(root.path().join("s").symlink_metadata().is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn stat_uses_lstat_for_symlinks() {
        use std::os::unix::fs::symlink;
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir(root.path().join("d")).unwrap();
        symlink("d", root.path().join("link_to_dir")).unwrap();
        // lstat reports the symlink itself, which is a symlink (not
        // a directory). is_dir is false because symlink_metadata
        // does not follow.
        let st = workspace.stat("link_to_dir").unwrap();
        assert!(!st.is_dir);
    }

    #[test]
    fn link_targets_finds_file_after_index() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_text("recipes/carbonara.md", "# Carbonara\n\n## Ingredients\n")
            .unwrap();
        workspace.index_file("recipes/carbonara.md").unwrap();
        let hits = workspace.link_targets("carb", 10).unwrap();
        assert!(hits
            .iter()
            .any(|h| h.path == "recipes/carbonara.md"
                && h.kind == crate::graph::LinkTargetKind::File));
        // Heading is also searchable by the same surface.
        let hits = workspace.link_targets("ingred", 10).unwrap();
        assert!(hits
            .iter()
            .any(|h| h.kind == crate::graph::LinkTargetKind::Heading
                && h.heading.as_deref() == Some("Ingredients")));
    }

    #[test]
    fn graph_handle_is_stable_after_metadata_open() {
        let (_cfg, _root, workspace) = fixture();
        // Calling graph() twice returns the same handle; this is
        // the contract the editor relies on for incremental
        // updates from the watcher.
        let _g1 = workspace.graph().unwrap();
        let _g2 = workspace.graph().unwrap();
    }

    #[test]
    fn session_blob_round_trip() {
        let (_cfg, _root, workspace) = fixture();
        workspace.put_session("win-1", b"layout-v1").unwrap();
        assert_eq!(
            workspace.get_session("win-1").unwrap().unwrap(),
            b"layout-v1"
        );
        workspace.put_session("win-1", b"layout-v2").unwrap();
        workspace.put_session("win-2", b"other").unwrap();
        let mut keys = workspace.list_sessions().unwrap();
        keys.sort();
        assert_eq!(keys, vec!["win-1", "win-2"]);
        workspace.delete_session("win-1").unwrap();
        assert!(workspace.get_session("win-1").unwrap().is_none());
        // Idempotent.
        workspace.delete_session("win-1").unwrap();
    }

    #[test]
    fn workspace_open_preserves_opaque_session_bytes() {
        let (cfg, root, workspace) = fixture();
        workspace.put_session("host-session", b"null").unwrap();
        drop(workspace);

        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let reopened = library.open_workspace(root.path()).unwrap();
        assert_eq!(
            reopened.get_session("host-session").unwrap().as_deref(),
            Some(&b"null"[..]),
        );
    }

    #[test]
    fn blob_key_validation_blocks_traversal() {
        let (_cfg, _root, workspace) = fixture();
        let err = workspace.put_session("../escape", b"x").unwrap_err();
        assert!(matches!(err, ChanError::InvalidKey(_)));
    }

    // ---- resolve_link ----

    fn link_fixture() -> (TempDir, TempDir, Arc<Workspace>) {
        let (cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("recipes")).unwrap();
        std::fs::write(root.path().join("recipes").join("pasta.md"), "# Pasta\n").unwrap();
        std::fs::write(root.path().join("intro.md"), "# Intro\n").unwrap();
        std::fs::write(root.path().join("note.txt"), "plain\n").unwrap();
        std::fs::write(root.path().join("README"), "no ext\n").unwrap();
        (cfg, root, workspace)
    }

    #[test]
    fn resolve_link_md_extension() {
        let (_cfg, _root, workspace) = link_fixture();
        let r = workspace.resolve_link("recipes/pasta").unwrap();
        assert_eq!(r.path, "recipes/pasta.md");
        assert_eq!(r.anchor, None);
        assert!(!r.is_dir);
    }

    #[test]
    fn resolve_link_directory_resolves_to_folder_with_is_dir() {
        let (_cfg, _root, workspace) = link_fixture();
        // `recipes` is a directory, not a file: no `.md`/`.txt`/exact
        // file candidate matches, so it resolves to the folder itself.
        let r = workspace.resolve_link("recipes").unwrap();
        assert_eq!(r.path, "recipes");
        assert!(r.is_dir);
    }

    #[test]
    fn resolve_link_file_is_not_dir() {
        let (_cfg, _root, workspace) = link_fixture();
        assert!(!workspace.resolve_link("intro").unwrap().is_dir);
    }

    #[test]
    fn resolve_link_with_anchor() {
        let (_cfg, _root, workspace) = link_fixture();
        let r = workspace.resolve_link("recipes/pasta#ingredients").unwrap();
        assert_eq!(r.path, "recipes/pasta.md");
        assert_eq!(r.anchor.as_deref(), Some("ingredients"));
    }

    #[test]
    fn resolve_link_txt_fallback() {
        let (_cfg, _root, workspace) = link_fixture();
        let r = workspace.resolve_link("note").unwrap();
        assert_eq!(r.path, "note.txt");
    }

    #[test]
    fn resolve_link_exact_match_no_extension() {
        let (_cfg, _root, workspace) = link_fixture();
        let r = workspace.resolve_link("README").unwrap();
        assert_eq!(r.path, "README");
    }

    #[test]
    fn resolve_link_prefers_md_over_txt() {
        let (_cfg, root, workspace) = link_fixture();
        // both intro.md AND intro.txt exist -> .md wins
        std::fs::write(root.path().join("intro.txt"), "plain\n").unwrap();
        let r = workspace.resolve_link("intro").unwrap();
        assert_eq!(r.path, "intro.md");
    }

    // ---- .txt is searchable but not a graph document ----

    /// Only Markdown (.md) is a graph document; .txt stays editable +
    /// BM25-searchable but is never a graph node. A full reindex must
    /// stage the .md node and skip the .txt, while BM25 still indexes the
    /// .txt content so a shared token finds both files.
    #[test]
    fn reindex_txt_searchable_but_not_a_graph_document() {
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("note.md"), "# Note\n\nzebraword\n").unwrap();
        std::fs::write(root.path().join("plain.txt"), "zebraword in plain text\n").unwrap();
        workspace.reindex(None).unwrap();

        let graph_files = workspace.graph().unwrap().files().unwrap();
        assert!(
            graph_files.iter().any(|p| p == "note.md"),
            "markdown must be a graph document: {graph_files:?}"
        );
        assert!(
            !graph_files.iter().any(|p| p == "plain.txt"),
            ".txt must not be a graph document: {graph_files:?}"
        );

        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 100,
            scope: None,
        };
        let hits: Vec<String> = workspace
            .search("zebraword", &opts)
            .unwrap()
            .hits
            .into_iter()
            .map(|h| h.path)
            .collect();
        assert!(
            hits.iter().any(|p| p == "plain.txt"),
            ".txt must stay BM25-searchable: {hits:?}"
        );
        assert!(
            hits.iter().any(|p| p == "note.md"),
            ".md must stay BM25-searchable: {hits:?}"
        );
    }

    /// The incremental per-file path keeps the same split: `index_file`
    /// on a .md creates a graph node, on a .txt it does not (but BM25
    /// still indexes it).
    #[test]
    fn index_file_txt_skips_graph_node() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_text("a.md", "# A\n\nmarkertoken\n")
            .unwrap();
        workspace
            .write_text("b.txt", "markertoken in plain text\n")
            .unwrap();
        workspace.index_file("a.md").unwrap();
        workspace.index_file("b.txt").unwrap();

        let graph_files = workspace.graph().unwrap().files().unwrap();
        assert!(
            graph_files.iter().any(|p| p == "a.md"),
            "markdown must be a graph node: {graph_files:?}"
        );
        assert!(
            !graph_files.iter().any(|p| p == "b.txt"),
            ".txt must not be a graph node: {graph_files:?}"
        );
    }

    #[test]
    fn resolve_link_nonexistent_returns_none() {
        let (_cfg, _root, workspace) = link_fixture();
        assert!(workspace.resolve_link("does/not/exist").is_none());
    }

    #[test]
    fn resolve_link_empty_target_returns_none() {
        let (_cfg, _root, workspace) = link_fixture();
        assert!(workspace.resolve_link("").is_none());
    }

    #[test]
    fn resolve_link_trailing_hash_drops_anchor() {
        let (_cfg, _root, workspace) = link_fixture();
        // `target#` (empty anchor) resolves the path with anchor None.
        let r = workspace.resolve_link("recipes/pasta#").unwrap();
        assert_eq!(r.path, "recipes/pasta.md");
        assert_eq!(r.anchor, None);
    }

    #[test]
    fn resolve_link_path_escape_rejected() {
        let (_cfg, _root, workspace) = link_fixture();
        // resolve_link goes through Workspace::exists which rejects
        // path traversal. Should return None, not panic.
        assert!(workspace.resolve_link("../etc/passwd").is_none());
    }

    /// The graph row drives the kind. An unindexed file still
    /// resolves (we found it on disk) but the kind defaults to
    /// `File` so the editor can render a generic doc pill while the
    /// indexer catches up.
    #[test]
    fn resolve_link_kind_defaults_to_file_when_unindexed() {
        let (_cfg, _root, workspace) = link_fixture();
        let r = workspace.resolve_link("recipes/pasta").unwrap();
        assert_eq!(r.kind, crate::graph::NodeKind::File);
    }

    /// After indexing a contact-frontmatter file, resolve_link's kind
    /// matches what the picker put in the graph. This is the path
    /// that drives the editor's kind-aware pill rendering.
    #[test]
    fn resolve_link_returns_contact_kind_for_contact_node() {
        let (_cfg, root, workspace) = link_fixture();
        std::fs::create_dir_all(root.path().join("Contacts")).unwrap();
        let contact = "---\nchan:\n  kind: contact\n---\n\n# Alice Anderson\n\n- **Email**: alice@example.com\n";
        std::fs::write(root.path().join("Contacts").join("Alice.md"), contact).unwrap();
        workspace.index_file("Contacts/Alice.md").unwrap();
        let r = workspace.resolve_link("Contacts/Alice").unwrap();
        assert_eq!(r.path, "Contacts/Alice.md");
        assert_eq!(r.kind, crate::graph::NodeKind::Contact);
    }

    /// Plain markdown files index as `NodeKind::File`; round-trip
    /// resolve_link to confirm the kind reflects the indexed value
    /// (not a constant default).
    #[test]
    fn resolve_link_returns_file_kind_for_plain_note() {
        let (_cfg, _root, workspace) = link_fixture();
        workspace.index_file("recipes/pasta.md").unwrap();
        let r = workspace.resolve_link("recipes/pasta").unwrap();
        assert_eq!(r.kind, crate::graph::NodeKind::File);
    }

    #[test]
    fn resolve_link_path_with_md_extension_unchanged() {
        let (_cfg, _root, workspace) = link_fixture();
        // If the user already wrote `[[recipes/pasta.md]]`, our
        // first probe is `recipes/pasta.md.md` which doesn't
        // exist; second is `.txt`; third is the exact path which
        // does. Resolves to the original verbatim.
        let r = workspace.resolve_link("recipes/pasta.md").unwrap();
        assert_eq!(r.path, "recipes/pasta.md");
    }

    #[test]
    fn non_markdown_text_has_no_tag_or_mention_edges() {
        let (_, _, _, edges, _, _) = parse_for_graph("notes.txt", "#tag @@name");
        assert!(edges.is_empty());
    }

    // ---- build_edges (link normalization) ----

    fn md_link(target: &str) -> markdown::Link {
        markdown::Link {
            target: target.to_string(),
            label: None,
            wiki: false,
        }
    }

    fn wiki_link(target: &str) -> markdown::Link {
        markdown::Link {
            target: target.to_string(),
            label: None,
            wiki: true,
        }
    }

    fn dsts(edges: &[crate::graph::Edge]) -> Vec<&str> {
        edges.iter().map(|e| e.dst.as_str()).collect()
    }

    #[test]
    fn build_edges_normalizes_workspace_rooted_markdown_link() {
        // `[link](/images/foo.png)` from notes/post.md should land
        // at dst=images/foo.png, not /images/foo.png.
        let edges = build_edges("notes/post.md", &[md_link("/images/foo.png")], &[]);
        assert_eq!(dsts(&edges), vec!["images/foo.png"]);
    }

    #[test]
    fn build_edges_normalizes_parent_relative_markdown_link() {
        // `[link](../images/foo.png)` from notes/post.md collapses
        // lexically to images/foo.png.
        let edges = build_edges("notes/post.md", &[md_link("../images/foo.png")], &[]);
        assert_eq!(dsts(&edges), vec!["images/foo.png"]);
    }

    #[test]
    fn build_edges_skips_external_markdown_link() {
        let edges = build_edges("notes/post.md", &[md_link("https://example.com/x")], &[]);
        assert!(edges.is_empty());
    }

    #[test]
    fn build_edges_skips_fragment_only_link() {
        let edges = build_edges("notes/post.md", &[md_link("#section")], &[]);
        assert!(edges.is_empty());
    }

    #[test]
    fn build_edges_skips_workspace_escape() {
        // `../../x.md` from a depth-1 file pops past the workspace root.
        let edges = build_edges("notes/post.md", &[md_link("../../x.md")], &[]);
        assert!(edges.is_empty());
    }

    #[test]
    fn build_edges_preserves_anchor_column() {
        let edges = build_edges("notes/post.md", &[md_link("/a.md#sec")], &[]);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].dst, "a.md");
        assert_eq!(edges[0].anchor.as_deref(), Some("sec"));
    }

    #[test]
    fn build_edges_drops_anchor_for_non_markdown_target() {
        // `![alt](img.png#width=300)` is the Obsidian image-sizing
        // syntax; the `#...` suffix is a render hint, not a heading
        // anchor. The graph edge must point at `img.png` with an
        // empty anchor so the inspector's backlinks query and the
        // anchor column itself stay semantically clean.
        let edges = build_edges("notes/post.md", &[md_link("img.png#width=300")], &[]);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].dst, "notes/img.png");
        assert!(edges[0].anchor.is_none(), "got: {:?}", edges[0].anchor);
    }

    #[test]
    fn build_edges_wiki_default_workspace_rooted() {
        // Plain `[[Contacts/Jane Doe]]` from any source dir resolves
        // to the workspace root. Matches the picker's existing insertion
        // form and keeps the smoke-test invariant.
        let edges = build_edges("notes/post.md", &[wiki_link("Contacts/Jane Doe")], &[]);
        assert_eq!(dsts(&edges), vec!["Contacts/Jane Doe"]);
    }

    #[test]
    fn build_edges_wiki_explicit_absolute() {
        let edges = build_edges("notes/post.md", &[wiki_link("/Contacts/Jane Doe")], &[]);
        assert_eq!(dsts(&edges), vec!["Contacts/Jane Doe"]);
    }

    #[test]
    fn build_edges_wiki_relative_walks_up() {
        // `[[../foo]]` from notes/post.md walks up to workspace root.
        let edges = build_edges("notes/post.md", &[wiki_link("../foo")], &[]);
        assert_eq!(dsts(&edges), vec!["foo"]);
    }

    #[test]
    fn build_edges_wiki_dot_relative_resolves_to_source_dir() {
        let edges = build_edges("notes/post.md", &[wiki_link("./sibling")], &[]);
        assert_eq!(dsts(&edges), vec!["notes/sibling"]);
    }

    // ---- rename_with_link_rewrite ---------------------------------------

    /// Set up two files and reindex so the graph knows about the
    /// `src -> dst` link. Returns the fixture handles plus the path
    /// strings so tests can rename and assert.
    fn rename_fixture(
        src_rel: &str,
        src_body: &str,
        dst_rel: &str,
        dst_body: &str,
    ) -> (TempDir, TempDir, Arc<Workspace>) {
        let (cfg, root, workspace) = fixture();
        // Create parent directories as needed (write_text only creates
        // the immediate parent at the cap-std layer).
        for p in [src_rel, dst_rel] {
            if let Some(slash) = p.rfind('/') {
                std::fs::create_dir_all(root.path().join(&p[..slash])).unwrap();
            }
        }
        workspace.write_text(dst_rel, dst_body).unwrap();
        workspace.write_text(src_rel, src_body).unwrap();
        // Build the graph so `backlinks` returns the right edge.
        workspace.reindex(None).unwrap();
        (cfg, root, workspace)
    }

    #[test]
    fn rename_with_link_rewrite_updates_inbound_markdown_link() {
        let (_cfg, _root, workspace) = rename_fixture(
            "src.md",
            "see [target](./old.md) for context\n",
            "old.md",
            "# Old\n",
        );
        let outcome = workspace
            .rename_with_link_rewrite("old.md", "new.md")
            .unwrap();
        assert_eq!(outcome.renamed, vec![("old.md".into(), "new.md".into())]);
        assert_eq!(outcome.rewritten, vec!["src.md".to_string()]);
        assert!(outcome.conflicts.is_empty());
        assert_eq!(
            workspace.read_text("src.md").unwrap(),
            "see [target](./new.md) for context\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_preserves_anchor() {
        let (_cfg, _root, workspace) = rename_fixture(
            "src.md",
            "see [target](./old.md#section-2) for context\n",
            "old.md",
            "# Old\n\n## Section 2\n",
        );
        workspace
            .rename_with_link_rewrite("old.md", "new.md")
            .unwrap();
        assert_eq!(
            workspace.read_text("src.md").unwrap(),
            "see [target](./new.md#section-2) for context\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_demotes_workspace_rooted_markdown_to_relative() {
        // Workspace-rooted markdown links (`/foo.md`) read as filesystem-
        // rooted in any renderer that isn't chan's own (browsers,
        // GitHub, Obsidian on export). We use every rewrite pass as
        // an opportunity to migrate them to the relative form so the
        // markdown round-trips outside chan.
        let (_cfg, _root, workspace) = rename_fixture(
            "notes/src.md",
            "see [target](/old.md) for context\n",
            "old.md",
            "# Old\n",
        );
        workspace
            .rename_with_link_rewrite("old.md", "deep/new.md")
            .unwrap();
        assert_eq!(
            workspace.read_text("notes/src.md").unwrap(),
            "see [target](../deep/new.md) for context\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_demotes_workspace_rooted_when_source_moves() {
        // Demotion also kicks in when the source file itself moves
        // and the target hadn't: the link is now relative-eligible
        // because the source's directory changed even if the target
        // didn't.
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("notes")).unwrap();
        workspace.write_text("home.md", "# Home\n").unwrap();
        workspace
            .write_text("notes/src.md", "see [home](/home.md) tail\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        workspace
            .rename_with_link_rewrite("notes/src.md", "archive/src.md")
            .unwrap();
        assert_eq!(
            workspace.read_text("archive/src.md").unwrap(),
            "see [home](../home.md) tail\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_handles_wiki_link() {
        // Wiki rewrites emit an explicit `./` or `../` prefix because
        // the bare `[[name]]` form means workspace-rooted by chan
        // convention; relativization needs the prefix to disambiguate.
        let (_cfg, _root, workspace) =
            rename_fixture("src.md", "see [[old]] for context\n", "old.md", "# Old\n");
        workspace
            .rename_with_link_rewrite("old.md", "archive/old.md")
            .unwrap();
        assert_eq!(
            workspace.read_text("src.md").unwrap(),
            "see [[./archive/old]] for context\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_handles_image_ref() {
        let (_cfg, _root, workspace) = fixture();
        std::fs::create_dir_all(_root.path().join("images")).unwrap();
        std::fs::write(
            _root.path().join("images").join("cat.png"),
            b"\x89PNG\r\n\x1a\n",
        )
        .unwrap();
        workspace
            .write_text("src.md", "![cat](images/cat.png) ok\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        workspace
            .rename_with_link_rewrite("images/cat.png", "img/cat.png")
            .unwrap();
        assert_eq!(
            workspace.read_text("src.md").unwrap(),
            "![cat](img/cat.png) ok\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_directory_rewrites_all_inbound() {
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("A")).unwrap();
        workspace.write_text("A/x.md", "# X\n").unwrap();
        workspace.write_text("A/y.md", "# Y\n").unwrap();
        workspace
            .write_text("src.md", "links: [x](A/x.md) and [y](A/y.md) end\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        workspace.rename_with_link_rewrite("A", "B").unwrap();
        assert_eq!(
            workspace.read_text("src.md").unwrap(),
            "links: [x](B/x.md) and [y](B/y.md) end\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_does_not_touch_external_links() {
        let (_cfg, _root, workspace) = rename_fixture(
            "src.md",
            "ext [a](https://example.com/old.md) and [b](./old.md)\n",
            "old.md",
            "# Old\n",
        );
        workspace
            .rename_with_link_rewrite("old.md", "new.md")
            .unwrap();
        assert_eq!(
            workspace.read_text("src.md").unwrap(),
            "ext [a](https://example.com/old.md) and [b](./new.md)\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_self_referential_relative_link() {
        // src lives inside the moved subtree; a relative link inside src
        // pointing at a sibling that ALSO moves with the rename should
        // stay valid (./sib.md still resolves correctly post-rename),
        // so no rewrite is required.
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("A")).unwrap();
        workspace
            .write_text("A/x.md", "see [sib](./sib.md)\n")
            .unwrap();
        workspace.write_text("A/sib.md", "# Sib\n").unwrap();
        workspace.reindex(None).unwrap();
        workspace.rename_with_link_rewrite("A", "B").unwrap();
        assert_eq!(
            workspace.read_text("B/x.md").unwrap(),
            "see [sib](./sib.md)\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_self_to_external_target() {
        // src moves but a link inside it points at a file OUTSIDE the
        // moved subtree. The relative reference must be re-relativized.
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("A")).unwrap();
        std::fs::create_dir_all(root.path().join("shared")).unwrap();
        workspace
            .write_text("A/x.md", "see [s](../shared/note.md)\n")
            .unwrap();
        workspace
            .write_text("shared/note.md", "# Shared\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        workspace.rename_with_link_rewrite("A", "deep/B").unwrap();
        // Source is now at deep/B/x.md. Relative to that, the target
        // is at ../../shared/note.md.
        assert_eq!(
            workspace.read_text("deep/B/x.md").unwrap(),
            "see [s](../../shared/note.md)\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_wiki_workspace_rooted_from_subdir() {
        // A wiki link `[[friends/alice]]` from a source file that lives in
        // `friends/` must resolve to the workspace-rooted `friends/alice`, not
        // to `friends/friends/alice` as plain `normalize_href` would do for a
        // bare relative path. build_edges applies this rule on the index side;
        // the rewrite callback mirrors it. After resolution, emit the new path
        // as an up-relative wiki target.
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("friends")).unwrap();
        workspace
            .write_text("friends/alice.md", "# Alice\n")
            .unwrap();
        workspace
            .write_text("friends/bob.md", "see [[friends/alice]] end\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        workspace
            .rename_with_link_rewrite("friends/alice.md", "archive/alice.md")
            .unwrap();
        assert_eq!(
            workspace.read_text("friends/bob.md").unwrap(),
            "see [[../archive/alice]] end\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_wiki_workspace_rooted_in_moved_source() {
        // When the source moves, its outgoing wiki links re-anchor
        // against the new source dir: `[[index]]` from a file moved
        // to `friends/` becomes `[[../index]]` so it still points at
        // the same file outside chan's renderer too.
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("friends")).unwrap();
        workspace.write_text("index.md", "# Index\n").unwrap();
        workspace
            .write_text("alice.md", "ref [[index]] tail\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        workspace
            .rename_with_link_rewrite("alice.md", "friends/alice.md")
            .unwrap();
        assert_eq!(
            workspace.read_text("friends/alice.md").unwrap(),
            "ref [[../index]] tail\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_chain_of_renames_on_same_file() {
        // Rename the same file twice between reindexes. The second
        // rename must still find the inbound backlink even though the
        // graph's src column was indexed against the original path.
        let (_cfg, _root, workspace) =
            rename_fixture("src.md", "see [a](./a.md) end\n", "a.md", "# A\n");
        workspace.rename_with_link_rewrite("a.md", "b.md").unwrap();
        // After the first rename, src.md points at ./b.md.
        assert_eq!(
            workspace.read_text("src.md").unwrap(),
            "see [a](./b.md) end\n",
        );
        // Now rename b.md to c.md WITHOUT reindexing. The graph still
        // records the inbound edge against the original "a.md" path,
        // so the second rename must use the cumulative log to find
        // src.md as a backlink source via the original name.
        workspace.rename_with_link_rewrite("b.md", "c.md").unwrap();
        assert_eq!(
            workspace.read_text("src.md").unwrap(),
            "see [a](./c.md) end\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_source_moved_in_prior_rename() {
        // The original failing scenario: source file moves first
        // (friends/alice.md -> archive/alice-2.md), then a target the
        // source references moves (notes/beta.md -> archive/beta.md).
        // The graph's backlinks query for the moved target returns the
        // source's ORIGINAL path; without the log we'd read at that
        // stale path, fail, and skip the rewrite. With the log we
        // translate to the source's current path and update the link.
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("notes")).unwrap();
        std::fs::create_dir_all(root.path().join("friends")).unwrap();
        workspace.write_text("notes/beta.md", "# Beta\n").unwrap();
        workspace
            .write_text("friends/alice.md", "ref [beta](../notes/beta.md)\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        // Move 1: source moves.
        workspace
            .rename_with_link_rewrite("friends/alice.md", "archive/alice-2.md")
            .unwrap();
        // Move 2: target moves. alice-2.md's `../notes/beta.md` must be
        // rewritten, which needs the graph to know alice's post-move src
        // path.
        workspace
            .rename_with_link_rewrite("notes/beta.md", "archive/beta.md")
            .unwrap();
        // Original href was `../notes/beta.md` (up-relative, no `./`),
        // so the rewritten bare-relative form is `beta.md`; the
        // dot-explicit prefix is only added when the original used it.
        assert_eq!(
            workspace.read_text("archive/alice-2.md").unwrap(),
            "ref [beta](beta.md)\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_log_cleared_by_reindex() {
        // After a reindex the graph is fresh and the cumulative log
        // becomes a liability (it could redirect a path the user has
        // re-created with new content). Reindex must clear it.
        let (_cfg, _root, workspace) =
            rename_fixture("src.md", "see [a](./a.md) end\n", "a.md", "# A\n");
        workspace.rename_with_link_rewrite("a.md", "b.md").unwrap();
        // Reindex now sees the fresh tree.
        workspace.reindex(None).unwrap();
        // Recreate a fresh file at the original name `a.md`. Without
        // the clear, the log would translate "a.md" to "b.md" and a
        // future rename of the FRESH a.md would behave wrongly.
        workspace.write_text("a.md", "# fresh A\n").unwrap();
        workspace
            .write_text("src2.md", "see [a](./a.md) end\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        // Renaming the fresh a.md to z.md should rewrite src2.md
        // without confusion from the prior log entry.
        workspace.rename_with_link_rewrite("a.md", "z.md").unwrap();
        assert_eq!(
            workspace.read_text("src2.md").unwrap(),
            "see [a](./z.md) end\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_returns_empty_outcome_for_no_backlinks() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("old.md", "# Old\n").unwrap();
        workspace.reindex(None).unwrap();
        let outcome = workspace
            .rename_with_link_rewrite("old.md", "new.md")
            .unwrap();
        assert_eq!(outcome.renamed, vec![("old.md".into(), "new.md".into())]);
        assert!(outcome.rewritten.is_empty());
        assert!(outcome.conflicts.is_empty());
    }

    // ---- FB capabilities: copy + collision resolution -------------------

    #[test]
    fn copy_duplicates_a_file_and_leaves_the_source() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a.md", "hello").unwrap();
        let out = workspace.copy("notes/a.md", "notes/b.md").unwrap();
        assert_eq!(out.created, vec!["notes/b.md".to_string()]);
        // Source untouched, destination a faithful duplicate.
        assert_eq!(workspace.read_text("notes/a.md").unwrap(), "hello");
        assert_eq!(workspace.read_text("notes/b.md").unwrap(), "hello");
    }

    #[test]
    fn copy_duplicates_a_directory_subtree_skipping_control_dirs() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("proj/a.md", "a").unwrap();
        workspace.write_text("proj/sub/b.md", "b").unwrap();
        // A .git control dir inside the source must NOT be duplicated.
        // Seed it directly on disk (write_text refuses control-dir
        // paths, which is exactly the gate we are NOT testing here).
        let git_dir = root.path().join("proj/.git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: x").unwrap();
        let out = workspace.copy("proj", "proj-copy").unwrap();
        assert_eq!(
            out.created,
            vec![
                "proj-copy/a.md".to_string(),
                "proj-copy/sub/b.md".to_string()
            ],
        );
        assert_eq!(workspace.read_text("proj-copy/a.md").unwrap(), "a");
        assert_eq!(workspace.read_text("proj-copy/sub/b.md").unwrap(), "b");
        // The control dir was skipped: its file does not exist in the copy.
        assert!(!workspace.exists("proj-copy/.git/HEAD"));
        // Source subtree is intact.
        assert_eq!(workspace.read_text("proj/a.md").unwrap(), "a");
    }

    #[test]
    fn a_destination_inside_the_source_is_refused_on_the_workspace_lane() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("proj/f.md", "f").unwrap();
        workspace.write_text("proj/sub/g.md", "g").unwrap();

        // The File Browser's own paste-into-itself: copy `proj`, enter it,
        // paste. The transfer plan reaches `Workspace::copy` with
        // exactly this pair and no containment check of its own. Without
        // the guard the destination is created first, then read back as one
        // of the source's entries, and the walk never ends.
        let dest = workspace.resolve_free_name("proj/sub", "proj").unwrap();
        assert_eq!(dest, "proj/sub/proj");
        assert!(matches!(
            workspace.copy("proj", &dest),
            Err(ChanError::DestinationInsideSource(path)) if path == "proj/sub/proj"
        ));
        assert!(matches!(
            workspace.copy("proj", "proj/deep/deeper"),
            Err(ChanError::DestinationInsideSource(_))
        ));

        // Refused before anything is written: no partial destination, not
        // even the destination's own parent.
        assert!(!workspace.exists("proj/sub/proj"));
        assert!(!workspace.exists("proj/deep"));
        assert!(!root.path().join("proj/sub/proj").exists());
        let mut kids: Vec<String> = std::fs::read_dir(root.path().join("proj"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        kids.sort();
        assert_eq!(kids, vec!["f.md".to_string(), "sub".to_string()]);

        // Copying onto itself is not this rule's case: it terminates on its
        // own and the already-exists refusal names it more accurately.
        assert!(matches!(
            workspace.copy("proj", "proj"),
            Err(ChanError::PathAlreadyExists(_))
        ));

        // A sibling whose name merely shares the source's prefix is not a
        // descendant, and still copies.
        workspace.copy("proj", "projector").unwrap();
        assert_eq!(workspace.read_text("projector/f.md").unwrap(), "f");
        assert_eq!(workspace.read_text("projector/sub/g.md").unwrap(), "g");
    }

    #[test]
    fn copy_refuses_an_existing_destination() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "x").unwrap();
        workspace.write_text("b.md", "y").unwrap();
        let err = workspace.copy("a.md", "b.md").unwrap_err();
        assert!(
            matches!(err, ChanError::PathAlreadyExists(ref path) if path == "b.md"),
            "an existing destination is a conflict: {err:?}"
        );
        // b.md was not clobbered.
        assert_eq!(workspace.read_text("b.md").unwrap(), "y");
    }

    #[test]
    fn copy_refuses_above_binary_budget_without_partial_destination() {
        let cap = 4096;
        let (_cfg, root, workspace) = fixture_with_transfer_cap(cap);
        std::fs::File::create(root.path().join("huge.bin"))
            .unwrap()
            .set_len(cap + 1)
            .unwrap();

        let error = workspace.copy("huge.bin", "copy.bin").unwrap_err();

        assert!(matches!(
            error,
            ChanError::WriteTooLarge {
                kind: "bytes",
                size,
                limit,
            } if size == cap + 1 && limit == cap
        ));
        assert!(!workspace.exists("copy.bin"));
        // Read the directory itself: listings hide the writer's temporaries.
        assert_eq!(
            std::fs::read_dir(root.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>(),
            vec![std::ffi::OsString::from("huge.bin")],
            "a rejected copy must remove its same-directory temp"
        );
    }

    #[test]
    fn resolve_free_name_suffixes_on_collision_before_extension() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a.md", "x").unwrap();
        // No collision: returns the bare path.
        assert_eq!(
            workspace.resolve_free_name("notes", "new.md").unwrap(),
            "notes/new.md"
        );
        // First collision -> " copy" before the extension.
        assert_eq!(
            workspace.resolve_free_name("notes", "a.md").unwrap(),
            "notes/a copy.md"
        );
        // Second collision -> " copy 2".
        workspace.write_text("notes/a copy.md", "x").unwrap();
        assert_eq!(
            workspace.resolve_free_name("notes", "a.md").unwrap(),
            "notes/a copy 2.md"
        );
    }

    #[test]
    fn resolve_free_name_skips_reserved_and_existing_destinations() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a copy.md", "occupied").unwrap();
        let reserved = HashSet::from(["notes/a.md".into(), "notes/a copy 2.md".into()]);
        assert_eq!(
            workspace
                .resolve_free_name_excluding("notes", "a.md", &reserved)
                .unwrap(),
            "notes/a copy 3.md"
        );
    }

    #[test]
    fn resolve_free_name_at_workspace_root_has_no_prefix() {
        let (_cfg, _root, workspace) = fixture();
        assert_eq!(workspace.resolve_free_name("", "top.md").unwrap(), "top.md");
    }

    #[test]
    fn split_name_ext_handles_dotfiles_and_no_extension() {
        assert_eq!(split_name_ext("foo.md"), ("foo".into(), ".md".into()));
        assert_eq!(
            split_name_ext("archive.tar.gz"),
            ("archive.tar".into(), ".gz".into())
        );
        // Dotfile: the leading dot is a prefix, not an extension.
        assert_eq!(
            split_name_ext(".gitignore"),
            (".gitignore".into(), String::new())
        );
        // No dot: whole name is the stem.
        assert_eq!(split_name_ext("README"), ("README".into(), String::new()));
        // Trailing dot stays part of the stem.
        assert_eq!(split_name_ext("weird."), ("weird.".into(), String::new()));
    }

    /// Records every generation announced to it, standing in for the server's
    /// indexer coordinator.
    #[derive(Default)]
    struct RecordingDriver {
        woken: std::sync::Mutex<Vec<WorkspaceGeneration>>,
        closed: AtomicBool,
    }

    impl RecordingDriver {
        fn woken(&self) -> Vec<WorkspaceGeneration> {
            self.woken.lock().unwrap().clone()
        }
    }

    impl RecoveryDriver for RecordingDriver {
        fn wake(&self, generation: WorkspaceGeneration) {
            self.woken.lock().unwrap().push(generation);
        }

        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::Relaxed)
        }
    }

    #[test]
    fn a_parked_pass_is_announced_to_the_driver() {
        // The defect: `request_policy_recovery` parked a pass and notified
        // nothing, so a `.gitignore` write left a generation that no worker
        // was ever told to claim.
        let (_cfg, _root, workspace) = fixture();
        let driver = Arc::new(RecordingDriver::default());
        workspace.set_recovery_driver(driver.clone());

        let policy = workspace.request_policy_recovery(RecoveryAction::Reconcile);
        assert_eq!(
            driver.woken(),
            vec![policy],
            "a policy-parked pass must reach the driver"
        );

        let lossy = workspace.request_recovery(RecoveryAction::FullRebuild);
        assert_eq!(
            driver.woken(),
            vec![policy, lossy],
            "a coalesced request must still announce the generation it landed on"
        );
    }

    #[test]
    fn installing_a_driver_announces_a_pass_parked_before_it() {
        // Covers the boot window: a pass can be parked between `open` and the
        // server installing its coordinator, and the wake-up for it would
        // otherwise have been sent to nobody and lost.
        let (_cfg, _root, workspace) = fixture();
        let generation = workspace.request_policy_recovery(RecoveryAction::Reconcile);

        let driver = Arc::new(RecordingDriver::default());
        workspace.set_recovery_driver(driver.clone());

        assert_eq!(driver.woken(), vec![generation]);
    }

    #[test]
    fn a_requeued_pass_is_announced_to_the_driver() {
        // The startup worker's bail path requeues the failed pass and then
        // returns for good. The requeue is the last thing it does, so unless
        // it announces, the pass is left pending with the only thread that
        // was executing it gone.
        let (_cfg, _root, workspace) = fixture();
        let driver = Arc::new(RecordingDriver::default());
        workspace.set_recovery_driver(driver.clone());

        let generation = workspace.request_policy_recovery(RecoveryAction::Reconcile);
        let pass = workspace.begin_recovery().expect("pass is claimable");
        assert!(workspace.recovery_status().pending.is_none());

        let status = workspace
            .finish_recovery(pass, RecoveryOutcome::Retry)
            .unwrap();

        assert_eq!(status.pending, Some(pass), "a retry requeues the pass");
        assert_eq!(
            driver.woken(),
            vec![generation, generation],
            "the requeue must be announced as well as the original request"
        );
    }

    #[test]
    fn a_completed_pass_is_not_announced() {
        // Waking on completion would hand the driver a generation with nothing
        // to do, and for the server's coordinator that is a spurious loop.
        let (_cfg, _root, workspace) = fixture();
        let driver = Arc::new(RecordingDriver::default());
        workspace.set_recovery_driver(driver.clone());

        let generation = workspace.request_policy_recovery(RecoveryAction::Reconcile);
        let pass = workspace.begin_recovery().unwrap();
        workspace
            .finish_recovery(pass, RecoveryOutcome::Complete)
            .unwrap();

        assert_eq!(driver.woken(), vec![generation]);
    }

    #[test]
    fn a_pending_pass_is_unowned_only_when_nothing_can_claim_it() {
        let (_cfg, _root, workspace) = fixture();
        // The startup worker for this fixture has no plan work, so a ready
        // workspace has no claimant -- and nothing to claim either.
        assert!(!workspace.recovery_is_unowned(), "nothing is pending");

        workspace.request_policy_recovery(RecoveryAction::Reconcile);
        assert!(
            workspace.recovery_is_unowned(),
            "pending, nothing active, no driver: this pass converges nowhere"
        );

        let pass = workspace.begin_recovery().unwrap();
        assert!(
            !workspace.recovery_is_unowned(),
            "an active pass is held by whoever began it"
        );

        workspace
            .finish_recovery(pass, RecoveryOutcome::Retry)
            .unwrap();
        assert!(workspace.recovery_is_unowned(), "requeued with no driver");

        workspace.set_recovery_driver(Arc::new(RecordingDriver::default()));
        assert!(
            !workspace.recovery_is_unowned(),
            "a driver is exactly what makes the pass claimable"
        );
    }

    #[test]
    fn parent_lists_name_answers_by_the_stored_spelling() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("Note.md", "# Note\n").unwrap();
        workspace.write_text("sub/Deep.md", "# Deep\n").unwrap();

        assert!(workspace.parent_lists_name("Note.md"));
        assert!(workspace.parent_lists_name("sub/Deep.md"));
        assert!(
            workspace.parent_lists_name("sub"),
            "a directory is listed by its parent"
        );
        assert!(!workspace.parent_lists_name("missing.md"));
        assert!(
            !workspace.parent_lists_name("gone/Deep.md"),
            "a path under a directory the root does not list is not listed"
        );
        assert!(
            !workspace.parent_lists_name("note.md"),
            "a spelling that differs only in case is not the listed name"
        );
        assert!(!workspace.parent_lists_name("sub/deep.md"));
    }

    #[test]
    fn listed_names_reads_each_parent_once() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a/one.md", "# One\n").unwrap();
        let mut listed = ListedNames::new(workspace.fs.dir());

        assert_eq!(listed.lists("a/one.md"), Some(true));
        std::fs::write(root.path().join("a/two.md"), "# Two\n").unwrap();

        assert_eq!(
            listed.lists("a/two.md"),
            Some(false),
            "the parent was listed once, before two.md existed"
        );
        assert_eq!(
            listed.lists("a/one.md/x"),
            None,
            "a listed entry that cannot be read as a directory leaves the answer unknown"
        );
    }

    /// A case-only rename made with no events, as while nothing was
    /// watching, is what a cold open's reconcile meets. On a case-insensitive
    /// volume the old spelling still resolves, so only the directory listing
    /// says it is gone.
    #[test]
    fn reconcile_forgets_a_spelling_its_directory_no_longer_lists() {
        let Some(base) =
            casefold_test_dir("reconcile_forgets_a_spelling_its_directory_no_longer_lists")
        else {
            return;
        };
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new_in(&base).unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("Note.md", "# Note\nbody\n").unwrap();
        workspace.reindex(None).unwrap();
        rename_case_only(root.path(), "Note.md", "note.md");

        let report = workspace.reconcile().unwrap();

        assert_eq!(
            workspace.graph().unwrap().files().unwrap(),
            vec!["note.md"],
            "reconcile must keep only the spelling the directory lists: {report:?}"
        );
        assert_eq!(workspace.indexed_paths().unwrap(), vec!["note.md"]);
        assert_eq!(report.forgotten, vec!["Note.md"]);
    }

    /// Every component of a stored path is a spelling the directory above it
    /// has to list, not only the file name.
    #[test]
    fn listed_names_checks_every_component() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a/b.md", "# B\n").unwrap();
        let mut listed = ListedNames::new(workspace.fs.dir());

        assert_eq!(
            listed.lists("A/b.md"),
            Some(false),
            "the root lists `a`, not `A`, so `A/b.md` is not listed rather than unknown"
        );
        assert_eq!(listed.lists("a/b.md"), Some(true));
        assert!(workspace.parent_lists_name("a/b.md"));
        assert!(!workspace.parent_lists_name("A/b.md"));
    }

    /// The directory form of the cold-open case-only rename: `Docs` becomes
    /// `docs` with no events. A lookup of `Docs/a.md` still succeeds, and the
    /// directory it resolves to lists `a.md`, so only the root's listing says
    /// the stored `Docs` is gone.
    #[test]
    fn reconcile_forgets_rows_under_a_directory_spelling_no_longer_listed() {
        let Some(base) =
            casefold_test_dir("reconcile_forgets_rows_under_a_directory_spelling_no_longer_listed")
        else {
            return;
        };
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new_in(&base).unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("Docs/a.md", "# A\nbody\n").unwrap();
        workspace.reindex(None).unwrap();
        rename_case_only(root.path(), "Docs", "docs");

        let report = workspace.reconcile().unwrap();

        assert_eq!(
            workspace.graph().unwrap().files().unwrap(),
            vec!["docs/a.md"],
            "reconcile must keep only rows under the directory spelling the root lists: {report:?}"
        );
        assert_eq!(workspace.indexed_paths().unwrap(), vec!["docs/a.md"]);
        assert_eq!(report.forgotten, vec!["Docs/a.md"]);
    }

    #[test]
    fn a_closed_driver_leaves_a_pending_pass_unowned() {
        let (_cfg, _root, workspace) = fixture();
        let driver = Arc::new(RecordingDriver::default());
        workspace.set_recovery_driver(driver.clone());
        workspace.request_policy_recovery(RecoveryAction::Reconcile);
        assert!(!workspace.recovery_is_unowned(), "an open driver claims it");

        driver.closed.store(true, Ordering::Relaxed);

        assert!(
            workspace.recovery_is_unowned(),
            "a driver that can no longer claim a pass counts as none"
        );
    }

    #[test]
    fn clearing_a_driver_removes_only_that_driver() {
        let (_cfg, _root, workspace) = fixture();
        let earlier: Arc<dyn RecoveryDriver> = Arc::new(RecordingDriver::default());
        let later = Arc::new(RecordingDriver::default());
        workspace.set_recovery_driver(earlier.clone());
        workspace.set_recovery_driver(later.clone());

        workspace.clear_recovery_driver(&earlier);
        let generation = workspace.request_policy_recovery(RecoveryAction::Reconcile);

        assert_eq!(
            later.woken(),
            vec![generation],
            "clearing a replaced driver must leave its successor installed"
        );
        assert!(!workspace.recovery_is_unowned());

        let later: Arc<dyn RecoveryDriver> = later;
        workspace.clear_recovery_driver(&later);
        assert!(
            workspace.recovery_is_unowned(),
            "clearing the installed driver uninstalls it"
        );
    }

    #[cfg(target_os = "linux")]
    static REPORT_PACING: std::sync::Mutex<Option<(std::path::PathBuf, Option<u32>)>> =
        std::sync::Mutex::new(None);

    #[cfg(target_os = "linux")]
    pub(super) fn record_report_pacing(workspace: &Workspace, steps: u32) {
        let mut observation = REPORT_PACING.lock().unwrap();
        if let Some((root, observed)) = observation.as_mut() {
            if root == workspace.root() {
                *observed = Some(steps);
            }
        }
    }

    // Descriptor limits belong to a process. The child changes only its own
    // limit, and observes the real pacing call's returned step count.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_report_cancel_skips_descriptor_pressure_pacing() {
        const CHILD: &str = "CHAN_TEST_REPORT_CANCEL_PACING_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let caller = std::thread::current()
                .name()
                .expect("libtest caller name")
                .to_owned();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "workspace::tests::a_report_cancel_skips_descriptor_pressure_pacing",
                    "--nocapture",
                    "--test-threads=2",
                    "--color=never",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "descriptor-pressure child failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains("test result: ok. 1 passed;"),
                "descriptor-pressure child did not run one test:\n{stdout}"
            );
            let passed = format!("test {caller} ... ok");
            assert!(
                stdout.lines().any(|line| line == passed),
                "descriptor-pressure child did not run its caller: {caller}\n{stdout}"
            );
            return;
        }

        let (_cfg, _root, workspace) = fixture();
        workspace.stop_open_recovery();
        workspace.write_text("a.rs", "fn a() {}\n").unwrap();
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: limit is a writable rlimit and remains live for the call.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        let original = limit;
        // Keep enough room for the cancelled scan to open its root while
        // leaving less than the pacing reserve, including the SQLite pool.
        limit.rlim_cur = 256.min(limit.rlim_max);
        // SAFETY: this child owns its descriptor limit; the hard limit stays.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        let mut fillers = Vec::new();
        loop {
            let snapshot = crate::fd_budget::snapshot().unwrap();
            if snapshot.limit.saturating_sub(snapshot.open) <= 16 {
                break;
            }
            fillers.push(std::fs::File::open("/dev/null").unwrap());
        }
        *REPORT_PACING.lock().unwrap() = Some((workspace.root().to_path_buf(), None));
        let cancel = AtomicBool::new(true);
        let result = workspace.report_cancelable(Some(&cancel));
        let steps = REPORT_PACING.lock().unwrap().take().unwrap().1;
        let control_steps = crate::fd_budget::pace_reindex_worker(None);
        drop(fillers);
        // SAFETY: original is the child process's unchanged hard limit and
        // saved soft limit. Restore before asserting or dropping the fixture.
        assert_eq!(
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &original) },
            0
        );
        assert!(
            control_steps > 0,
            "the child did not establish descriptor pressure"
        );
        assert_eq!(
            steps,
            Some(0),
            "a cancelled report waited for descriptor headroom"
        );
        assert!(matches!(result, Err(ChanError::Cancelled)), "{result:?}");
        assert!(workspace.report.get().is_none());
    }

    static CANCEL_AFTER_REPORT_OPEN: std::sync::Mutex<Vec<std::path::PathBuf>> =
        std::sync::Mutex::new(Vec::new());

    pub(super) fn cancel_after_report_open(workspace: &Workspace, cancel: Option<&AtomicBool>) {
        let armed = {
            let mut roots = CANCEL_AFTER_REPORT_OPEN.lock().unwrap();
            roots
                .iter()
                .position(|root| root == workspace.root())
                .map(|index| roots.swap_remove(index))
        };
        if armed.is_some() {
            workspace.refresh_repository_scope().unwrap();
            cancel.unwrap().store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn a_report_cancel_reaches_the_refresh_after_initialization() {
        let (_cfg, _root, workspace) = fixture();
        workspace.stop_open_recovery();
        workspace.write_text("a.rs", "fn a() {}\n").unwrap();
        let scanned = workspace.scope_policy().generation().get();
        CANCEL_AFTER_REPORT_OPEN
            .lock()
            .unwrap()
            .push(workspace.root().to_path_buf());
        let cancel = AtomicBool::new(false);
        let result = workspace.report_cancelable(Some(&cancel));
        assert!(
            matches!(result, Err(ChanError::Cancelled)),
            "the refresh after report initialization ignored cancellation: {result:?}"
        );
        assert!(cancel.load(Ordering::Relaxed));
        assert_eq!(
            workspace.report.get().unwrap().policy_generation(),
            Some(scanned)
        );
        assert_ne!(workspace.scope_policy().generation().get(), scanned);
        assert_eq!(workspace.report().unwrap().files.len(), 1);
        assert_eq!(
            workspace.report.get().unwrap().policy_generation(),
            Some(workspace.scope_policy().generation().get())
        );
    }

    #[test]
    fn a_search_cancel_reaches_its_report_rescan() {
        use crate::workspace_search::{WorkspaceSearchDomain, WorkspaceSearchRequest};

        let (_cfg, _root, workspace) = fixture();
        workspace.stop_open_recovery();
        workspace.write_text("a.rs", "fn a() {}\n").unwrap();
        assert_eq!(workspace.report().unwrap().files.len(), 1);
        let scanned = workspace.report.get().unwrap().policy_generation();
        workspace.refresh_repository_scope().unwrap();
        workspace.reconcile().unwrap();
        assert!(workspace.readiness().is_ready());
        assert_eq!(workspace.report.get().unwrap().policy_generation(), scanned);
        crate::workspace_search::CANCEL_BEFORE_REPORT
            .lock()
            .unwrap()
            .push(workspace.root().to_path_buf());
        let cancel = AtomicBool::new(false);
        // An absent match produces no seed that could mask an ignored flag.
        let result = workspace.workspace_search_cancelable(
            &WorkspaceSearchRequest {
                query: Some("absent-token".into()),
                domains: vec![WorkspaceSearchDomain::File],
                ..WorkspaceSearchRequest::default()
            },
            Some(&cancel),
        );
        assert!(
            matches!(result, Err(ChanError::Cancelled)),
            "the search's report rescan ignored cancellation: {result:?}"
        );
        assert!(cancel.load(Ordering::Relaxed));
        assert_eq!(workspace.report.get().unwrap().policy_generation(), scanned);
    }

    // Both scans the report runs on a caller's behalf stop on its flag: the
    // cold one and the rescan after a scope change. Neither leaves a
    // replacement behind, so the next call scans again.
    #[test]
    fn a_cancelled_report_scan_keeps_the_cached_report() {
        let (_cfg, _dir, workspace) = fixture();
        workspace.stop_open_recovery();
        workspace.write_text("a.rs", "fn a() {}\n").unwrap();
        let cancel = AtomicBool::new(true);
        let cold = workspace.report_cancelable(Some(&cancel));
        assert!(
            matches!(cold, Err(ChanError::Cancelled)),
            "a cancelled cold scan returned {:?}",
            cold.as_ref().map(|report| report.files.len())
        );
        assert!(
            workspace.report.get().is_none(),
            "a cancelled cold scan cached a report"
        );
        assert_eq!(workspace.report().unwrap().files.len(), 1);
        let scanned = workspace.report.get().unwrap().policy_generation();
        workspace.refresh_repository_scope().unwrap();
        let rescan = workspace.report_for_prefix_cancelable("", Some(&cancel));
        assert!(
            matches!(rescan, Err(ChanError::Cancelled)),
            "a cancelled rescan returned {:?}",
            rescan.as_ref().map(|report| report.files.len())
        );
        assert_eq!(
            workspace.report.get().unwrap().policy_generation(),
            scanned,
            "a cancelled rescan replaced the cached report"
        );
        assert_eq!(workspace.report().unwrap().files.len(), 1);
        assert_ne!(workspace.report.get().unwrap().policy_generation(), scanned);
    }

    /// `remove_if_empty` on a filesystem without the native no-replace
    /// rename, where the move aside detaches the file itself.
    #[cfg(unix)]
    mod empty_removal_without_native_rename {
        use super::*;
        use crate::no_replace::hooks::{self, Arm};
        use std::cell::Cell;
        use std::io::Write as _;
        use std::os::unix::fs::MetadataExt as _;

        fn private_names(dir: &Path) -> Vec<String> {
            std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with(".chan-write-"))
                .collect()
        }

        /// A program that holds the empty file open from before the removal
        /// writes to it once it is aside: the moved inode is that program's
        /// file, so it goes back holding the text, at its name or, when
        /// another file took the name meanwhile, beside it.
        #[test]
        fn a_file_written_through_an_open_handle_while_aside_is_kept() {
            let (_cfg, root, workspace) = fixture();
            for name in ["kept.md", "beside.md"] {
                workspace.write_text(name, "").unwrap();
            }
            let _forced = hooks::force(Arm::Link);
            for (name, retaken) in [("kept.md", false), ("beside.md", true)] {
                let path = root.path().join(name);
                let inode = std::fs::metadata(&path).unwrap().ino();
                let mut held = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
                let wrote = Arc::new(AtomicBool::new(false));
                let _hook = empty_removal_hooks::at(
                    &workspace.root().join(name),
                    empty_removal_hooks::Step::MovedAside,
                    {
                        let (wrote, path) = (Arc::clone(&wrote), path.clone());
                        move || {
                            held.write_all(b"agent text\n").unwrap();
                            if retaken {
                                std::fs::write(&path, "another program's file\n").unwrap();
                            }
                            wrote.store(true, Ordering::SeqCst);
                        }
                    },
                );
                let returned = Cell::new(0);

                let answer = workspace
                    .remove_if_empty(name, || returned.set(returned.get() + 1))
                    .unwrap();

                assert!(wrote.load(Ordering::SeqCst), "{name}: the writer never ran");
                assert_eq!(returned.get(), 1, "{name}");
                let kept_at = if retaken {
                    assert_eq!(
                        answer,
                        EmptyRemoval::KeptBeside("beside copy.md".to_string())
                    );
                    assert_eq!(
                        std::fs::read_to_string(&path).unwrap(),
                        "another program's file\n"
                    );
                    root.path().join("beside copy.md")
                } else {
                    assert_eq!(answer, EmptyRemoval::Kept);
                    path
                };
                assert_eq!(
                    std::fs::read_to_string(&kept_at).unwrap(),
                    "agent text\n",
                    "{name}"
                );
                assert_eq!(std::fs::metadata(&kept_at).unwrap().ino(), inode, "{name}");
                assert_eq!(private_names(root.path()), Vec::<String>::new(), "{name}");
            }
            assert!(workspace.trash_list().unwrap().is_empty());
        }

        #[test]
        fn an_empty_file_is_trashed() {
            let (_cfg, root, workspace) = fixture();
            workspace.write_text("empty.md", "").unwrap();
            let _forced = hooks::force(Arm::Link);
            let returned = Cell::new(false);

            let answer = workspace
                .remove_if_empty("empty.md", || returned.set(true))
                .unwrap();

            assert_eq!(answer, EmptyRemoval::Removed);
            assert!(!returned.get(), "nothing went back");
            assert!(std::fs::symlink_metadata(root.path().join("empty.md")).is_err());
            let trashed: Vec<String> = workspace
                .trash_list()
                .unwrap()
                .into_iter()
                .map(|entry| entry.original_path)
                .collect();
            assert_eq!(trashed, ["empty.md"]);
            assert_eq!(private_names(root.path()), Vec::<String>::new());
        }

        /// Without hard links either, a file moved aside could not be put
        /// back without the risk of replacing another, so nothing is moved.
        #[test]
        fn without_hard_links_an_empty_file_is_refused_and_left_at_its_name() {
            let (_cfg, root, workspace) = fixture();
            workspace.write_text("empty.md", "").unwrap();
            let inode = std::fs::metadata(root.path().join("empty.md"))
                .unwrap()
                .ino();
            let _forced = hooks::force(Arm::Copy);

            let refused = workspace.remove_if_empty("empty.md", || {});

            assert!(
                matches!(refused, Err(ChanError::NoReplaceUnsupported { .. })),
                "{refused:?}"
            );
            assert_eq!(
                std::fs::metadata(root.path().join("empty.md"))
                    .unwrap()
                    .ino(),
                inode
            );
            assert!(workspace.trash_list().unwrap().is_empty());
            assert_eq!(private_names(root.path()), Vec::<String>::new());
        }
    }
}

/// The exclusive directory create, the streamed and staged creates and the
/// judged replace, through the workspace facade.
#[cfg(test)]
mod create_new_facade_tests {
    use super::*;

    fn workspace() -> (tempfile::TempDir, tempfile::TempDir, Arc<Workspace>) {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let library = crate::Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        (cfg, root, workspace)
    }

    fn assert_taken<T: std::fmt::Debug>(result: &Result<T>, rel: &str) {
        assert!(
            matches!(result, Err(ChanError::PathAlreadyExists(path)) if path == rel),
            "{rel}: {result:?}"
        );
    }

    #[test]
    fn create_dir_new_makes_only_a_free_leaf() {
        let (_cfg, root, workspace) = workspace();
        std::fs::write(root.path().join("file"), "theirs").unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();

        assert_taken(&workspace.create_dir_new("file"), "file");
        assert_taken(&workspace.create_dir_new("dir"), "dir");
        let through_file = workspace.create_dir_new("file/sub");
        assert!(
            through_file.is_err() && !matches!(through_file, Err(ChanError::PathAlreadyExists(_))),
            "{through_file:?}"
        );
        let late = root.path().join("late");
        let fired = Arc::new(AtomicBool::new(false));
        let _hook = crate::judged_publish_hooks::set(&workspace.root().join("late"), {
            let (late, fired) = (late.clone(), Arc::clone(&fired));
            move || {
                fired.store(true, Ordering::SeqCst);
                std::fs::create_dir(&late).expect("make directory");
                std::fs::write(late.join("inner"), "theirs").expect("write inner");
            }
        });
        let raced = workspace.create_dir_new("late");
        workspace.create_dir_new("a/b/c").unwrap();

        assert!(fired.load(Ordering::SeqCst));
        assert_taken(&raced, "late");
        assert_eq!(
            std::fs::read_to_string(late.join("inner")).unwrap(),
            "theirs"
        );
        assert!(root.path().join("a/b/c").is_dir());
    }

    #[test]
    fn creates_and_judged_replaces_take_their_publication_through_the_facade() {
        let (_cfg, root, workspace) = workspace();
        let staged = workspace
            .stage_create_stream("staged.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"mine")
            })
            .unwrap();
        let target = root.path().join("staged.md");
        let fired = Arc::new(AtomicBool::new(false));
        let _hook = crate::judged_publish_hooks::set(&workspace.root().join("staged.md"), {
            let (target, fired) = (target.clone(), Arc::clone(&fired));
            move || {
                fired.store(true, Ordering::SeqCst);
                std::fs::write(target, "theirs").expect("write theirs");
            }
        });
        assert_taken(&workspace.commit_staged_create_new(staged), "staged.md");
        assert!(fired.load(Ordering::SeqCst));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "theirs");

        workspace
            .create_atomic_stream("streamed.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"first")
            })
            .unwrap();
        assert_taken(
            &workspace.create_atomic_stream("streamed.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"again")
            }),
            "streamed.md",
        );

        let judgment = workspace.judge_file("streamed.md").unwrap();
        let staged = workspace
            .stage_atomic_stream("streamed.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"second")
            })
            .unwrap();
        workspace.commit_staged_judged(staged, judgment).unwrap();
        workspace
            .write_atomic_stream_judged("streamed.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"third")
            })
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("streamed.md")).unwrap(),
            "third"
        );
    }

    /// A judged text publication through the facade: a staged upload read
    /// as text, a judged look at the file it is staged over, the upload
    /// published as another text over the judged file, and a text published
    /// with no staged write, refused once the judged file was written and
    /// landing over a file judged again.
    #[test]
    fn judged_text_publications_take_their_answers_through_the_facade() {
        let (_cfg, root, workspace) = workspace();
        let target = root.path().join("note.md");
        std::fs::write(&target, "on disk\n").unwrap();
        let judgment = workspace.judge_file("note.md").unwrap();
        let staged = workspace
            .stage_atomic_stream("note.md", AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"uploaded\r\n")
            })
            .unwrap();

        assert_eq!(
            workspace
                .read_staged_text(&staged, TEXT_WRITE_LIMIT)
                .unwrap(),
            "uploaded\r\n"
        );
        assert_eq!(
            workspace.judged_look("note.md", &judgment).unwrap(),
            crate::JudgedLook::Live {
                stat: workspace.stat("note.md").unwrap(),
                sha256: crate::loaded_text_sha256("on disk\n"),
            }
        );
        let stat = workspace
            .publish_staged_text_judged(staged, judgment, "uploaded\n")
            .unwrap();
        assert_eq!(
            (stat, std::fs::read_to_string(&target).unwrap()),
            (workspace.stat("note.md").unwrap(), "uploaded\n".to_string())
        );

        let judgment = workspace.judge_file("note.md").unwrap();
        std::fs::write(&target, "theirs\n").unwrap();
        assert_eq!(
            workspace.judged_look("note.md", &judgment).unwrap(),
            crate::JudgedLook::Moved
        );
        let failed = workspace
            .write_text_judged_reported("note.md", judgment, "mine\n")
            .unwrap_err();
        assert!(
            matches!(failed.error, ChanError::WriteConflict { .. }),
            "{:?}",
            failed.error
        );
        assert_eq!(
            (failed.published, std::fs::read_to_string(&target).unwrap()),
            (Published::No, "theirs\n".to_string())
        );
        let judgment = workspace.judge_file("note.md").unwrap();
        workspace
            .write_text_judged_reported("note.md", judgment, "mine\n")
            .unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "mine\n");
    }

    /// A create that makes its own folders, through the facade: the look
    /// names the missing folders, each is made and owned, a stage opens in
    /// the deepest and is fed on another thread, synced ahead and
    /// committed, in each form; a one-shot create lands beside it; the
    /// owned folders are taken back deepest first, stopping at the first
    /// one kept.
    #[test]
    fn a_create_that_makes_its_own_folders_runs_through_the_facade() {
        const TEXT: AtomicWriteKind = AtomicWriteKind::Text;
        let (_cfg, root, workspace) = workspace();
        let folders = workspace.missing_folders("a/b/c.md").unwrap();
        assert_eq!(
            (folders.existing.as_str(), folders.missing.as_slice()),
            ("", ["a".to_string(), "a/b".to_string()].as_slice())
        );
        let owned: Vec<OwnedFolder> = folders
            .missing
            .iter()
            .map(|rel| match workspace.make_folder(rel) {
                Ok(MadeFolder::Made(owned)) => owned,
                other => panic!("{rel}: {other:?}"),
            })
            .collect();
        assert!(matches!(
            workspace.make_folder("a"),
            Ok(MadeFolder::AlreadyADirectory)
        ));

        let open = workspace
            .open_create_stage_in_existing("a/b/c.md", TEXT)
            .unwrap();
        let mut staged = std::thread::spawn({
            let workspace = Arc::clone(&workspace);
            move || workspace.feed_stage(open, |sink| sink.write_chunk(b"mine"))
        })
        .join()
        .unwrap()
        .unwrap();
        workspace.sync_staged_create(&mut staged).unwrap();
        workspace.commit_staged_create_new(staged).unwrap();
        workspace.create_file_in_existing("a/b/d.md", "").unwrap();
        assert!(matches!(
            workspace.create_file_in_existing("x/d.md", ""),
            Err(ChanError::NotFound(_))
        ));
        let judgment = workspace.judge_file("a/b/c.md").unwrap();
        let open = workspace.open_stage_in_existing("a/b/c.md", TEXT).unwrap();
        let mut staged = workspace
            .feed_stage(open, |sink| sink.write_chunk(b"judged"))
            .unwrap();
        workspace
            .sync_staged_judged(&mut staged, &judgment)
            .unwrap();
        workspace.commit_staged_judged(staged, judgment).unwrap();
        let open = workspace.open_stage_in_existing("a/b/d.md", TEXT).unwrap();
        let mut staged = workspace
            .feed_stage(open, |sink| sink.write_chunk(b"replaced"))
            .unwrap();
        workspace.sync_staged_replace(&mut staged).unwrap();
        workspace.commit_staged(staged).unwrap();
        let read = |rel: &str| std::fs::read_to_string(root.path().join(rel)).unwrap();
        assert_eq!(
            (read("a/b/c.md"), read("a/b/d.md")),
            ("judged".into(), "replaced".into())
        );

        let take_back = || {
            let mut answers = Vec::new();
            for folder in owned.iter().rev() {
                let removed = workspace.remove_owned_folder(folder).is_removed();
                answers.push((folder.path().to_string(), removed));
                if !removed {
                    break;
                }
            }
            answers
        };
        assert_eq!(take_back(), [("a/b".to_string(), false)]);
        std::fs::remove_file(root.path().join("a/b/c.md")).unwrap();
        std::fs::remove_file(root.path().join("a/b/d.md")).unwrap();
        assert_eq!(
            take_back(),
            [("a/b".to_string(), true), ("a".to_string(), true)]
        );
        assert!(std::fs::symlink_metadata(root.path().join("a")).is_err());
    }
}

/// The conditional text write's reported create, and the fixtures the
/// write and look suites share, which need nothing of Unix.
#[cfg(test)]
mod reported_create_tests {
    use super::*;

    pub(super) fn workspace() -> (tempfile::TempDir, tempfile::TempDir, Arc<Workspace>) {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let library = crate::Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        (cfg, root, workspace)
    }

    pub(super) fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A create-only write whose name another program takes after the
    /// write's look and before its publication call is refused by that call
    /// as a write conflict with nothing exposed, on the no-replace rename
    /// and, where there is one, on the hard link, and the other program's
    /// file is kept.
    #[test]
    fn a_reported_create_refused_as_taken_published_nothing() {
        use crate::no_replace::hooks::{self, Arm, Point};
        let arms: &[Arm] = if cfg!(unix) {
            &[Arm::Native, Arm::Link]
        } else {
            &[Arm::Native]
        };
        for &arm in arms {
            let (_cfg, root, workspace) = workspace();
            let file = root.path().join("a.md");
            let took = Arc::new(AtomicBool::new(false));
            let _hook = cas_write_hooks::before_publish(&workspace.root().join("a.md"), {
                let (file, took) = (file.clone(), Arc::clone(&took));
                move || {
                    std::fs::write(&file, "theirs").unwrap();
                    took.store(true, Ordering::SeqCst);
                }
            });
            let _forced = hooks::force(arm);
            let linked = Arc::new(AtomicBool::new(false));
            if arm == Arm::Link {
                let linked = Arc::clone(&linked);
                hooks::at(Point::Link, move || {
                    linked.store(true, Ordering::SeqCst);
                    Ok(())
                });
            }
            let failed = workspace
                .write_text_if_unchanged_reported("a.md", None, None, "mine")
                .unwrap_err();
            assert!(
                took.load(Ordering::SeqCst),
                "{arm:?}: the other file was not put"
            );
            assert_eq!(
                linked.load(Ordering::SeqCst),
                arm == Arm::Link,
                "{arm:?}: the link arm ran or did not"
            );
            assert!(
                matches!(failed.error, ChanError::WriteConflict { .. }),
                "{arm:?}: {:?}",
                failed.error
            );
            assert_eq!(
                (
                    failed.published,
                    std::fs::read_to_string(&file).unwrap(),
                    entries(root.path()),
                ),
                (
                    Published::No,
                    "theirs".to_string(),
                    vec!["a.md".to_string()]
                ),
                "{arm:?}"
            );
        }
    }
}

/// The conditional text write that reports whether it published, read at
/// the durability seam.
#[cfg(all(test, unix))]
mod reported_write_tests {
    use super::reported_create_tests::{entries, workspace};
    use super::*;
    use crate::fs_ops::durability_hooks::{self, Node, ObserverGuard, Op};
    use std::sync::Mutex;

    pub(super) fn node(path: &Path) -> Node {
        durability_hooks::node(path).unwrap()
    }

    /// The operations the seam met on one thread while it lives, in order.
    pub(super) struct Seen {
        ops: Arc<Mutex<Vec<Op>>>,
        _guard: ObserverGuard,
    }

    impl Seen {
        pub(super) fn ops(&self) -> Vec<Op> {
            self.ops.lock().unwrap().clone()
        }

        /// The operations from the first publication call on, that call
        /// included.
        pub(super) fn after_publication(&self) -> Vec<Op> {
            from_publication(self.ops())
        }
    }

    fn from_publication(ops: Vec<Op>) -> Vec<Op> {
        let at = ops
            .iter()
            .position(|op| matches!(op, Op::Publish { .. }))
            .unwrap_or_else(|| panic!("no publication call among {ops:?}"));
        ops[at..].to_vec()
    }

    pub(super) fn published(dir: &Path, leaf: &str) -> Op {
        Op::Publish {
            dir: node(dir),
            leaf: leaf.into(),
        }
    }

    fn synced(dirs: &[&Path]) -> Vec<Op> {
        dirs.iter().map(|dir| Op::SyncDir(node(dir))).collect()
    }

    /// Record what the seam meets on the thread `on`, and answer each of
    /// those operations as `fail` says.
    fn watch_thread(
        on: std::thread::ThreadId,
        fail: impl Fn(&Op) -> std::io::Result<()> + Send + Sync + 'static,
    ) -> Seen {
        let ops = Arc::new(Mutex::new(Vec::new()));
        let guard = durability_hooks::observe({
            let ops = Arc::clone(&ops);
            move |op| {
                if std::thread::current().id() != on {
                    return Ok(());
                }
                ops.lock().unwrap().push(op.clone());
                fail(op)
            }
        });
        Seen { ops, _guard: guard }
    }

    pub(super) fn watch(fail: impl Fn(&Op) -> std::io::Result<()> + Send + Sync + 'static) -> Seen {
        watch_thread(std::thread::current().id(), fail)
    }

    /// A write that fails at its temporary, by an injected failure of the
    /// temporary's sync or by a body over the text budget, published
    /// nothing: the file is as it was and no publication call was made.
    #[test]
    fn a_reported_write_failing_at_its_temporary_published_nothing() {
        let (_cfg, root, workspace) = workspace();
        workspace.write_text("a.md", "before").unwrap();
        let token = workspace.stat("a.md").unwrap().mtime_ns;
        let seen = watch(|op| match op {
            Op::SyncFile(_) => Err(std::io::Error::other("injected temporary sync failure")),
            _ => Ok(()),
        });
        let failed = workspace
            .write_text_if_unchanged_reported("a.md", token, None, "after")
            .unwrap_err();
        let ops = seen.ops();
        drop(seen);
        assert_eq!(failed.published, Published::No, "{:?}", failed.error);
        assert!(
            matches!(ops.first(), Some(Op::SyncFile(_))),
            "the injected failure did not fire: {ops:?}"
        );
        assert!(
            !ops.iter().any(|op| matches!(op, Op::Publish { .. })),
            "{ops:?}"
        );

        let too_long = "x".repeat(TEXT_WRITE_LIMIT as usize + 1);
        let failed = workspace
            .write_text_if_unchanged_reported("new.md", None, None, &too_long)
            .unwrap_err();
        assert_eq!(failed.published, Published::No, "{:?}", failed.error);
        assert_eq!(
            (
                std::fs::read_to_string(root.path().join("a.md")).unwrap(),
                entries(root.path()),
            ),
            ("before".to_string(), vec!["a.md".to_string()])
        );
    }

    /// A directory sync that fails after the rename is a write whose file
    /// may hold its text, and does.
    #[test]
    fn a_reported_write_failing_at_the_sync_after_its_rename_may_have_published() {
        let (_cfg, root, workspace) = workspace();
        workspace.write_text("a.md", "before").unwrap();
        let token = workspace.stat("a.md").unwrap().mtime_ns;
        let _fault = crate::fs_ops::published_dir_sync_faults::fail_next(root.path()).unwrap();
        let failed = workspace
            .write_text_if_unchanged_reported("a.md", token, None, "after")
            .unwrap_err();
        assert!(
            failed
                .error
                .to_string()
                .contains("injected directory sync failure"),
            "{:?}",
            failed.error
        );
        assert_eq!(
            (
                failed.published,
                std::fs::read_to_string(root.path().join("a.md")).unwrap()
            ),
            (Published::Unknown, "after".to_string())
        );
    }

    /// A final stat that fails, after the file took its name, may follow a
    /// published write: here another program removes the file once the
    /// write's directory is synced, and the stat finds no file.
    #[test]
    fn a_reported_write_failing_at_its_final_stat_may_have_published() {
        let (_cfg, root, workspace) = workspace();
        let file = root.path().join("a.md");
        let folder = node(root.path());
        let removed = Arc::new(AtomicBool::new(false));
        let seen = watch({
            let removed = Arc::clone(&removed);
            move |op| {
                if *op == Op::SyncDir(folder) && !removed.swap(true, Ordering::SeqCst) {
                    std::fs::remove_file(&file)?;
                }
                Ok(())
            }
        });
        let failed = workspace
            .write_text_if_unchanged_reported("a.md", None, None, "mine")
            .unwrap_err();
        drop(seen);
        assert!(removed.load(Ordering::SeqCst), "the removal did not run");
        assert!(
            matches!(failed.error, ChanError::NotFound(_)),
            "{:?}",
            failed.error
        );
        assert_eq!(failed.published, Published::Unknown);
    }

    /// The compare-and-swap's refusals, a stale time and bytes that
    /// changed under a kept time, are write conflicts that published
    /// nothing; a write it lets through answers the file's stat.
    #[test]
    fn a_reported_compare_and_swap_refusal_published_nothing() {
        let (_cfg, root, workspace) = workspace();
        workspace.write_text("a.md", "baseline").unwrap();
        let stale = workspace
            .write_text_if_unchanged_reported("a.md", Some(0), None, "mine")
            .unwrap_err();
        let token = workspace.stat("a.md").unwrap().mtime_ns;
        let changed = workspace
            .write_text_if_unchanged_reported("a.md", token, Some("not what is there"), "mine")
            .unwrap_err();
        for failed in [&stale, &changed] {
            assert!(
                matches!(failed.error, ChanError::WriteConflict { .. }),
                "{:?}",
                failed.error
            );
            assert_eq!(failed.published, Published::No);
        }
        assert_eq!(
            std::fs::read_to_string(root.path().join("a.md")).unwrap(),
            "baseline"
        );
        let stat = workspace
            .write_text_if_unchanged_reported("a.md", token, Some("baseline"), "mine")
            .unwrap();
        assert_eq!(
            (
                stat,
                std::fs::read_to_string(root.path().join("a.md")).unwrap()
            ),
            (workspace.stat("a.md").unwrap(), "mine".to_string())
        );
    }

    /// A create into folders it makes syncs, after its publication call,
    /// the file's folder and then each folder above it up to and with the
    /// root, nearest first.
    #[test]
    fn a_reported_create_syncs_the_folders_it_made_up_to_the_root() {
        let (_cfg, root, workspace) = workspace();
        let seen = watch(|_| Ok(()));
        workspace
            .write_text_if_unchanged_reported("a/b/c.md", None, None, "mine")
            .unwrap();
        let ops = seen.after_publication();
        drop(seen);
        let (a, b) = (root.path().join("a"), root.path().join("a/b"));
        let mut expected = vec![published(&b, "c.md")];
        expected.extend(synced(&[&b, &a, root.path()]));
        assert_eq!(ops, expected);
    }

    /// The folders a failed attempt made and never synced are synced by the
    /// next write into them, though that write makes none.
    #[test]
    fn a_reported_create_syncs_the_folders_a_failed_attempt_left() {
        let (_cfg, root, workspace) = workspace();
        let failed = {
            let _seen = watch(|op| match op {
                Op::SyncFile(_) => Err(std::io::Error::other("injected temporary sync failure")),
                _ => Ok(()),
            });
            workspace
                .write_text_if_unchanged_reported("a/b/c.md", None, None, "mine")
                .unwrap_err()
        };
        let (a, b) = (root.path().join("a"), root.path().join("a/b"));
        assert_eq!(
            (failed.published, b.is_dir(), entries(&b)),
            (Published::No, true, Vec::<String>::new()),
            "{:?}",
            failed.error
        );
        let seen = watch(|_| Ok(()));
        workspace
            .write_text_if_unchanged_reported("a/b/c.md", None, None, "mine")
            .unwrap();
        let ops = seen.after_publication();
        drop(seen);
        let mut expected = vec![published(&b, "c.md")];
        expected.extend(synced(&[&b, &a, root.path()]));
        assert_eq!(ops, expected);
    }

    /// A replacement of a file in folders another program made a moment
    /// before syncs every folder up to the root.
    #[test]
    fn a_reported_replacement_syncs_every_folder_up_to_the_root() {
        let (_cfg, root, workspace) = workspace();
        let (a, b) = (root.path().join("a"), root.path().join("a/b"));
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(b.join("c.md"), "theirs").unwrap();
        let token = workspace.stat("a/b/c.md").unwrap().mtime_ns;
        let seen = watch(|_| Ok(()));
        workspace
            .write_text_if_unchanged_reported("a/b/c.md", token, None, "mine")
            .unwrap();
        let ops = seen.after_publication();
        drop(seen);
        let mut expected = vec![published(&b, "c.md")];
        expected.extend(synced(&[&b, &a, root.path()]));
        assert_eq!(ops, expected);
        assert_eq!(std::fs::read_to_string(b.join("c.md")).unwrap(), "mine");
    }

    /// A sync of a folder above the file's own that fails is a failure
    /// after the publication: the file may hold the write, and does.
    #[test]
    fn a_reported_write_whose_sync_above_its_folder_fails_may_have_published() {
        let (_cfg, root, workspace) = workspace();
        let (a, b) = (root.path().join("a"), root.path().join("a/b"));
        std::fs::create_dir_all(&b).unwrap();
        let failing = Op::SyncDir(node(&a));
        let seen = watch(move |op| {
            if *op == failing {
                return Err(std::io::Error::other(
                    "injected sync failure above the folder",
                ));
            }
            Ok(())
        });
        let failed = workspace
            .write_text_if_unchanged_reported("a/b/c.md", None, None, "mine")
            .unwrap_err();
        let ops = seen.after_publication();
        drop(seen);
        assert!(
            failed
                .error
                .to_string()
                .contains("injected sync failure above"),
            "{:?}",
            failed.error
        );
        let mut expected = vec![published(&b, "c.md")];
        expected.extend(synced(&[&b, &a]));
        assert_eq!(
            (
                failed.published,
                ops,
                std::fs::read_to_string(b.join("c.md")).unwrap()
            ),
            (Published::Unknown, expected, "mine".to_string())
        );
    }

    /// A folder moved out of the root after the rename, before the climb
    /// opens its parents: the climb reaches the top of the directory tree
    /// without meeting the root, the write may have published, nothing
    /// above the file's folder is synced, and the call returns.
    #[test]
    fn a_reported_write_whose_folder_left_the_root_syncs_nothing_above_it() {
        let (_cfg, root, workspace) = workspace();
        let outside = tempfile::TempDir::new().unwrap();
        let (a, b) = (root.path().join("a"), root.path().join("a/b"));
        std::fs::create_dir_all(&b).unwrap();
        let (a_node, b_node) = (node(&a), node(&b));
        let above = [a_node, node(outside.path()), node(root.path())];
        let moved = Arc::new(AtomicBool::new(false));
        let (sent, received) = std::sync::mpsc::channel();
        let writer = std::thread::spawn({
            let (workspace, moved) = (Arc::clone(&workspace), Arc::clone(&moved));
            let away = outside.path().join("a");
            move || {
                let seen = watch(move |op| {
                    if *op == Op::SyncDir(b_node) && !moved.swap(true, Ordering::SeqCst) {
                        std::fs::rename(&a, &away)?;
                    }
                    Ok(())
                });
                let written =
                    workspace.write_text_if_unchanged_reported("a/b/c.md", None, None, "mine");
                let _ = sent.send((written, seen.ops()));
            }
        });
        let (written, ops) = received
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the write returned within its bound");
        writer.join().unwrap();
        assert!(moved.load(Ordering::SeqCst), "the folder was not moved");
        let failed = written.unwrap_err();
        assert_eq!(failed.published, Published::Unknown, "{:?}", failed.error);
        assert!(
            failed.error.to_string().contains("the workspace root"),
            "the write failed for another reason than its climb: {:?}",
            failed.error
        );
        let ops = from_publication(ops);
        assert!(
            matches!(ops.as_slice(), [Op::Publish { .. }, Op::SyncDir(own)] if *own == b_node),
            "{ops:?}"
        );
        assert!(
            !ops.iter()
                .any(|op| matches!(op, Op::SyncDir(dir) if above.contains(dir))),
            "{ops:?}"
        );
        assert_eq!(
            std::fs::read_to_string(outside.path().join("a/b/c.md")).unwrap(),
            "mine"
        );
    }

    /// The plain conditional write syncs the file's folder alone.
    #[test]
    fn the_plain_conditional_write_syncs_its_folder_alone() {
        let (_cfg, root, workspace) = workspace();
        let b = root.path().join("a/b");
        std::fs::create_dir_all(&b).unwrap();
        let seen = watch(|_| Ok(()));
        workspace
            .write_text_if_unchanged("a/b/c.md", None, None, "mine")
            .unwrap();
        let ops = seen.after_publication();
        drop(seen);
        assert_eq!(ops, vec![published(&b, "c.md"), Op::SyncDir(node(&b))]);
    }

    /// A document reached through a symlinked folder under the root: the
    /// folders synced are the ones the file really lies in.
    #[test]
    fn a_reported_write_through_a_symlinked_folder_syncs_the_real_folders() {
        let (_cfg, root, workspace) = workspace();
        let (real, sub) = (root.path().join("real"), root.path().join("real/sub"));
        std::fs::create_dir_all(&sub).unwrap();
        std::os::unix::fs::symlink("real/sub", root.path().join("link")).unwrap();
        let seen = watch(|_| Ok(()));
        workspace
            .write_text_if_unchanged_reported("link/c.md", None, None, "mine")
            .unwrap();
        let ops = seen.after_publication();
        drop(seen);
        let mut expected = vec![published(&sub, "c.md")];
        expected.extend(synced(&[&sub, &real, root.path()]));
        assert_eq!(ops, expected);
        assert_eq!(std::fs::read_to_string(sub.join("c.md")).unwrap(), "mine");
    }

    /// The reported create stops at the hard link. With the arms forced past
    /// the link it publishes nothing and never creates the file at its
    /// name; forced to the link it publishes by the link. The plain write
    /// forced past the link still copies into place.
    #[test]
    fn a_reported_create_never_copies_into_place() {
        use crate::no_replace::hooks::{self, Arm, Point};
        let (_cfg, root, workspace) = workspace();
        let _ = hooks::file_arm();
        {
            let _forced = hooks::force(Arm::Copy);
            let created = Arc::new(AtomicBool::new(false));
            hooks::at(Point::Created, {
                let created = Arc::clone(&created);
                move || {
                    created.store(true, Ordering::SeqCst);
                    Ok(())
                }
            });
            let result = workspace.write_text_if_unchanged_reported("a.md", None, None, "mine");
            assert!(
                matches!(
                    &result,
                    Err(WriteFailure {
                        error: ChanError::NoReplaceUnsupported { path },
                        published: Published::No,
                    }) if path == Path::new("a.md")
                ),
                "{result:?}"
            );
            assert_eq!(
                (
                    created.load(Ordering::SeqCst),
                    hooks::file_arm(),
                    entries(root.path())
                ),
                (false, None, Vec::<String>::new()),
                "(an exclusive create, the arm that placed a file, the entries)"
            );
        }
        {
            let _forced = hooks::force(Arm::Link);
            let stat = workspace
                .write_text_if_unchanged_reported("b.md", None, None, "mine")
                .unwrap();
            assert_eq!(
                (
                    hooks::file_arm(),
                    std::fs::read_to_string(root.path().join("b.md")).unwrap(),
                    stat
                ),
                (
                    Some(Arm::Link),
                    "mine".to_string(),
                    workspace.stat("b.md").unwrap()
                )
            );
        }
        {
            let _forced = hooks::force(Arm::Copy);
            workspace
                .write_text_if_unchanged("c.md", None, None, "mine")
                .unwrap();
            assert_eq!(
                (
                    hooks::file_arm(),
                    std::fs::read_to_string(root.path().join("c.md")).unwrap()
                ),
                (Some(Arm::Copy), "mine".to_string())
            );
        }
    }
}

/// The plain text write and the create into an existing folder that report
/// whether they published, where neither needs Unix.
#[cfg(test)]
mod reported_text_create_tests {
    use super::reported_create_tests::{entries, workspace};
    use super::*;

    /// A create of content into an existing folder whose name another
    /// program takes after every look and just before the publication call
    /// is refused by that call as a taken name with nothing exposed, on the
    /// no-replace rename and, where there is one, on the hard link, and the
    /// other program's file is kept.
    #[test]
    fn a_reported_create_in_an_existing_folder_refused_as_taken_published_nothing() {
        use crate::no_replace::hooks::{self, Arm, Point};
        let arms: &[Arm] = if cfg!(unix) {
            &[Arm::Native, Arm::Link]
        } else {
            &[Arm::Native]
        };
        for &arm in arms {
            let (_cfg, root, workspace) = workspace();
            let dir = root.path().join("dir");
            std::fs::create_dir(&dir).unwrap();
            let file = dir.join("a.md");
            let _forced = hooks::force(arm);
            let took = Arc::new(AtomicBool::new(false));
            hooks::at(Point::Publish, {
                let (file, took) = (file.clone(), Arc::clone(&took));
                move || {
                    std::fs::write(&file, "theirs")?;
                    took.store(true, Ordering::SeqCst);
                    Ok(())
                }
            });
            let linked = Arc::new(AtomicBool::new(false));
            if arm == Arm::Link {
                let linked = Arc::clone(&linked);
                hooks::at(Point::Link, move || {
                    linked.store(true, Ordering::SeqCst);
                    Ok(())
                });
            }
            let failed = workspace
                .create_file_in_existing_reported("dir/a.md", "mine")
                .unwrap_err();
            assert!(
                took.load(Ordering::SeqCst),
                "{arm:?}: the other file was not put"
            );
            assert_eq!(
                linked.load(Ordering::SeqCst),
                arm == Arm::Link,
                "{arm:?}: the link arm ran or did not"
            );
            assert_eq!(
                (
                    format!("{:?}", failed.error),
                    failed.published,
                    std::fs::read_to_string(&file).unwrap(),
                    entries(&dir),
                ),
                (
                    "PathAlreadyExists(\"dir/a.md\")".to_string(),
                    Published::No,
                    "theirs".to_string(),
                    vec!["a.md".to_string()]
                ),
                "{arm:?}"
            );
        }
    }

    /// An empty create into an existing folder whose name is taken before
    /// its look, or at its publish step just before its exclusive create,
    /// is refused as a taken name with nothing exposed, and the other
    /// program's files are kept.
    #[test]
    fn a_reported_empty_create_in_an_existing_folder_refused_as_taken_published_nothing() {
        let (_cfg, root, workspace) = workspace();
        let dir = root.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("early.md"), "theirs").unwrap();
        let took = Arc::new(AtomicBool::new(false));
        let _hook = crate::judged_publish_hooks::set(&workspace.root().join("dir/late.md"), {
            let (late, took) = (dir.join("late.md"), Arc::clone(&took));
            move || {
                std::fs::write(late, "theirs").expect("put the other file");
                took.store(true, Ordering::SeqCst);
            }
        });
        let answers: Vec<(String, Published)> = ["dir/early.md", "dir/late.md"]
            .into_iter()
            .map(|rel| {
                let failed = workspace
                    .create_file_in_existing_reported(rel, "")
                    .unwrap_err();
                (format!("{:?}", failed.error), failed.published)
            })
            .collect();
        assert!(took.load(Ordering::SeqCst), "the late file was not put");
        assert_eq!(
            answers,
            [
                (
                    "PathAlreadyExists(\"dir/early.md\")".to_string(),
                    Published::No
                ),
                (
                    "PathAlreadyExists(\"dir/late.md\")".to_string(),
                    Published::No
                ),
            ]
        );
        assert_eq!(
            (
                std::fs::read_to_string(dir.join("early.md")).unwrap(),
                std::fs::read_to_string(dir.join("late.md")).unwrap(),
                entries(&dir),
            ),
            (
                "theirs".to_string(),
                "theirs".to_string(),
                vec!["early.md".to_string(), "late.md".to_string()]
            )
        );
    }

    /// A create into a missing folder, empty or with content, is not found,
    /// naming the folder, and published nothing.
    #[test]
    fn a_reported_create_in_a_missing_folder_published_nothing() {
        let (_cfg, root, workspace) = workspace();
        let answers: Vec<(&str, String, Published)> = ["", "mine"]
            .into_iter()
            .map(|content| {
                let failed = workspace
                    .create_file_in_existing_reported("gone/sub/a.md", content)
                    .unwrap_err();
                (content, format!("{:?}", failed.error), failed.published)
            })
            .collect();
        let missing = "NotFound(\"not found: gone/sub\")".to_string();
        assert_eq!(
            answers,
            [
                ("", missing.clone(), Published::No),
                ("mine", missing, Published::No),
            ]
        );
        assert_eq!(entries(root.path()), Vec::<String>::new());
    }
}

/// The plain text write and the create into an existing folder that report
/// whether they published, read at the durability seam and with the root
/// moved under them.
#[cfg(all(test, unix))]
mod reported_text_write_tests {
    use super::reported_create_tests::{entries, workspace};
    use super::reported_write_tests::{node, published, watch};
    use super::*;
    use crate::fs_ops::durability_hooks::Op;
    use crate::fs_ops::published_dir_sync_faults;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::PathBuf;

    /// Another program renames the workspace's root `root` to `moved` and,
    /// with `replace`, makes a new directory at its path.
    fn move_root(root: &Path, moved: &Path, replace: bool) -> std::io::Result<()> {
        std::fs::rename(root, moved)?;
        if replace {
            std::fs::create_dir(root)?;
        }
        Ok(())
    }

    /// The names directly under `dir`, or `None` where nothing is at `dir`.
    fn names_at(dir: &Path) -> Option<Vec<String>> {
        dir.exists().then(|| entries(dir))
    }

    /// Whether this process ignores permission bits, as root does.
    fn is_root() -> bool {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }

    /// Whether `error` is the loss of the root at `root`.
    fn root_missing(error: &ChanError, root: &Path) -> bool {
        matches!(error, ChanError::WorkspaceRootMissing(path) if path == root)
    }

    /// A plain text write whose folder sync fails after its rename may have
    /// published, and did: the name holds the new text.
    #[test]
    fn a_reported_text_write_failing_at_the_sync_after_its_rename_may_have_published() {
        let (_cfg, root, workspace) = workspace();
        workspace.write_text("a.md", "before").unwrap();
        let _fault = published_dir_sync_faults::fail_next(root.path()).unwrap();
        let failed = workspace.write_text_reported("a.md", "after").unwrap_err();
        assert!(
            matches!(
                &failed.error,
                ChanError::Io(message) if message.contains("injected directory sync failure")
            ),
            "{:?}",
            failed.error
        );
        assert_eq!(
            (
                failed.published,
                std::fs::read_to_string(root.path().join("a.md")).unwrap()
            ),
            (Published::Unknown, "after".to_string())
        );
    }

    /// A plain text write that fails at its temporary, by an injected
    /// failure of the temporary's sync or by a body over the text budget,
    /// published nothing: the file is as it was and no publication call was
    /// made.
    #[test]
    fn a_reported_text_write_failing_at_its_temporary_published_nothing() {
        let (_cfg, root, workspace) = workspace();
        workspace.write_text("a.md", "before").unwrap();
        let seen = watch(|op| match op {
            Op::SyncFile(_) => Err(std::io::Error::other("injected temporary sync failure")),
            _ => Ok(()),
        });
        let failed = workspace.write_text_reported("a.md", "after").unwrap_err();
        let ops = seen.ops();
        drop(seen);
        assert!(
            matches!(
                &failed.error,
                ChanError::Io(message) if message.contains("injected temporary sync failure")
            ),
            "{:?}",
            failed.error
        );
        assert_eq!(failed.published, Published::No);
        assert!(
            matches!(ops.first(), Some(Op::SyncFile(_))),
            "the injected failure did not fire: {ops:?}"
        );
        assert!(
            !ops.iter().any(|op| matches!(op, Op::Publish { .. })),
            "{ops:?}"
        );

        let too_long = "x".repeat(TEXT_WRITE_LIMIT as usize + 1);
        let failed = workspace
            .write_text_reported("new.md", &too_long)
            .unwrap_err();
        assert!(
            matches!(failed.error, ChanError::WriteTooLarge { .. }),
            "{:?}",
            failed.error
        );
        assert_eq!(failed.published, Published::No);
        assert_eq!(
            (
                std::fs::read_to_string(root.path().join("a.md")).unwrap(),
                entries(root.path()),
            ),
            ("before".to_string(), vec!["a.md".to_string()])
        );
    }

    /// A plain text write whose root another program replaces once the
    /// file took its name, at the sync of its folder, answers the root's
    /// loss and may have published: the moved root holds the new text and
    /// the new directory at the root's path holds nothing.
    #[test]
    fn a_reported_text_write_whose_root_is_replaced_after_its_rename_may_have_published() {
        let (_cfg, root, workspace) = workspace();
        let root_path = workspace.root().to_path_buf();
        workspace.write_text("a.md", "before").unwrap();
        let aside = tempfile::TempDir::new().unwrap();
        let moved = aside.path().join("moved");
        let (folder, publication) = (node(&root_path), published(&root_path, "a.md"));
        let swapped = Arc::new(AtomicBool::new(false));
        let seen = watch({
            let (root, moved) = (root_path.clone(), moved.clone());
            let swapped = Arc::clone(&swapped);
            move |op| {
                if *op == Op::SyncDir(folder) && !swapped.swap(true, Ordering::SeqCst) {
                    move_root(&root, &moved, true)?;
                }
                Ok(())
            }
        });
        let failed = workspace.write_text_reported("a.md", "after").unwrap_err();
        let ops = seen.after_publication();
        drop(seen);
        assert!(swapped.load(Ordering::SeqCst), "the root was not replaced");
        assert!(
            root_missing(&failed.error, &root_path),
            "{:?}",
            failed.error
        );
        assert_eq!(
            (
                failed.published,
                ops,
                std::fs::read_to_string(moved.join("a.md")).unwrap(),
                entries(root.path()),
            ),
            (
                Published::Unknown,
                vec![publication, Op::SyncDir(folder)],
                "after".to_string(),
                Vec::<String>::new()
            )
        );
    }

    /// A create of content into an existing folder whose folder sync fails
    /// after its rename may have published, and did: the name holds the
    /// file.
    #[test]
    fn a_reported_create_in_an_existing_folder_failing_at_the_sync_after_its_rename_may_have_published(
    ) {
        let (_cfg, root, workspace) = workspace();
        let dir = root.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        let _fault = published_dir_sync_faults::fail_next(&dir).unwrap();
        let failed = workspace
            .create_file_in_existing_reported("dir/a.md", "mine")
            .unwrap_err();
        assert!(
            matches!(
                &failed.error,
                ChanError::Io(message) if message.contains("injected directory sync failure")
            ),
            "{:?}",
            failed.error
        );
        assert_eq!(
            (
                failed.published,
                std::fs::read_to_string(dir.join("a.md")).unwrap()
            ),
            (Published::Unknown, "mine".to_string())
        );
    }

    /// A create of content into an existing folder whose root another
    /// program moves away once the file took its name, at the sync of its
    /// folder, answers the root's loss and may have published: the moved
    /// root holds the file.
    #[test]
    fn a_reported_create_in_an_existing_folder_whose_root_moves_after_its_rename_may_have_published(
    ) {
        let (_cfg, _root, workspace) = workspace();
        let root_path = workspace.root().to_path_buf();
        let dir = root_path.join("dir");
        std::fs::create_dir(&dir).unwrap();
        let aside = tempfile::TempDir::new().unwrap();
        let moved = aside.path().join("moved");
        let (folder, publication) = (node(&dir), published(&dir, "a.md"));
        let swapped = Arc::new(AtomicBool::new(false));
        let seen = watch({
            let (root, moved) = (root_path.clone(), moved.clone());
            let swapped = Arc::clone(&swapped);
            move |op| {
                if *op == Op::SyncDir(folder) && !swapped.swap(true, Ordering::SeqCst) {
                    move_root(&root, &moved, false)?;
                }
                Ok(())
            }
        });
        let failed = workspace
            .create_file_in_existing_reported("dir/a.md", "mine")
            .unwrap_err();
        let ops = seen.after_publication();
        drop(seen);
        assert!(swapped.load(Ordering::SeqCst), "the root was not moved");
        assert!(
            root_missing(&failed.error, &root_path),
            "{:?}",
            failed.error
        );
        assert_eq!(
            (
                failed.published,
                ops,
                std::fs::read_to_string(moved.join("dir/a.md")).unwrap(),
                names_at(&root_path),
            ),
            (
                Published::Unknown,
                vec![publication, Op::SyncDir(folder)],
                "mine".to_string(),
                None
            )
        );
    }

    /// An empty create into an existing folder whose root another program
    /// moves away just after the exclusive create made the file answers the
    /// root's loss and may have published: the moved root holds the empty
    /// file.
    #[test]
    fn a_reported_empty_create_in_an_existing_folder_whose_root_moves_after_its_claim_may_have_published(
    ) {
        let (_cfg, _root, workspace) = workspace();
        let root_path = workspace.root().to_path_buf();
        std::fs::create_dir(root_path.join("dir")).unwrap();
        let aside = tempfile::TempDir::new().unwrap();
        let moved = aside.path().join("moved");
        let swapped = Arc::new(AtomicBool::new(false));
        let _hook = empty_create_hooks::after_claim(&root_path.join("dir/a.md"), {
            let (root, moved) = (root_path.clone(), moved.clone());
            let swapped = Arc::clone(&swapped);
            move || {
                move_root(&root, &moved, false).expect("move the root away");
                swapped.store(true, Ordering::SeqCst);
            }
        });
        let failed = workspace
            .create_file_in_existing_reported("dir/a.md", "")
            .unwrap_err();
        assert!(swapped.load(Ordering::SeqCst), "the root was not moved");
        assert!(
            root_missing(&failed.error, &root_path),
            "{:?}",
            failed.error
        );
        assert_eq!(
            (
                failed.published,
                std::fs::read_to_string(moved.join("dir/a.md")).unwrap(),
                names_at(&root_path),
            ),
            (Published::Unknown, String::new(), None)
        );
    }

    /// An empty create into an existing folder this process cannot write in
    /// is refused by its exclusive create, the claim of the name itself, so
    /// it may have published: the answer is the refused create's error, and
    /// here the folder holds nothing.
    #[test]
    fn a_reported_empty_create_refused_by_its_exclusive_create_may_have_published() {
        if is_root() {
            eprintln!("SKIPPED: the effective uid is 0, which writes in a read-only folder");
            return;
        }
        let (_cfg, root, workspace) = workspace();
        let dir = root.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let _restore = super::look_tests::ModeGuard(dir.clone(), 0o755);
        let failed = workspace
            .create_file_in_existing_reported("dir/a.md", "")
            .unwrap_err();
        assert!(
            matches!(
                &failed.error,
                ChanError::Io(message) if message.contains("Permission denied")
            ),
            "{:?}",
            failed.error
        );
        assert_eq!(
            (failed.published, entries(&dir)),
            (Published::Unknown, Vec::<String>::new())
        );
    }

    /// A create into an existing folder, empty or with content, whose root
    /// another program moves away at the publish step, or replaces with a
    /// new directory at its path, answers the root's loss and published
    /// nothing: neither the moved root nor the new directory holds anything
    /// of it.
    #[test]
    fn a_reported_create_in_an_existing_folder_whose_root_moves_at_its_publish_step_published_nothing(
    ) {
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        let mut errors = Vec::new();
        for content in ["", "mine"] {
            for replace in [false, true] {
                let (_cfg, _root, workspace) = workspace();
                let root_path: PathBuf = workspace.root().to_path_buf();
                std::fs::create_dir(root_path.join("dir")).unwrap();
                let aside = tempfile::TempDir::new().unwrap();
                let moved = aside.path().join("moved");
                let swapped = Arc::new(AtomicBool::new(false));
                let _hook = crate::judged_publish_hooks::set(&root_path.join("dir/a.md"), {
                    let (root, moved) = (root_path.clone(), moved.clone());
                    let swapped = Arc::clone(&swapped);
                    move || {
                        move_root(&root, &moved, replace).expect("move the root");
                        swapped.store(true, Ordering::SeqCst);
                    }
                });
                let failed = workspace
                    .create_file_in_existing_reported("dir/a.md", content)
                    .unwrap_err();
                answers.push((
                    content,
                    replace,
                    swapped.load(Ordering::SeqCst),
                    root_missing(&failed.error, &root_path),
                    failed.published,
                    entries(&moved.join("dir")),
                    names_at(&root_path),
                ));
                errors.push(format!("{:?}", failed.error));
                expected.push((
                    content,
                    replace,
                    true,
                    true,
                    Published::No,
                    Vec::<String>::new(),
                    replace.then(Vec::<String>::new),
                ));
            }
        }
        assert_eq!(
            answers, expected,
            "(the content, a new directory put at the root's path, the step ran, the root's loss \
             answered, the status, the moved folder, the root's path) {errors:?}"
        );
    }

    /// The plain text write and the create of content into an existing
    /// folder each sync, after the publication call, the file's folder
    /// alone.
    #[test]
    fn a_reported_text_write_and_create_sync_their_folder_alone() {
        let (_cfg, root, workspace) = workspace();
        let b = root.path().join("a/b");
        std::fs::create_dir_all(&b).unwrap();
        let seen = watch(|_| Ok(()));
        workspace
            .write_text_reported("a/b/c.md", "written")
            .unwrap();
        let written = seen.after_publication();
        drop(seen);
        let seen = watch(|_| Ok(()));
        workspace
            .create_file_in_existing_reported("a/b/d.md", "created")
            .unwrap();
        let created = seen.after_publication();
        drop(seen);
        assert_eq!(
            (written, created),
            (
                vec![published(&b, "c.md"), Op::SyncDir(node(&b))],
                vec![published(&b, "d.md"), Op::SyncDir(node(&b))]
            )
        );
        assert_eq!(
            (
                std::fs::read_to_string(b.join("c.md")).unwrap(),
                std::fs::read_to_string(b.join("d.md")).unwrap()
            ),
            ("written".to_string(), "created".to_string())
        );
    }
}

/// The look and its sync of what it read. The look's reads run on every
/// platform; what needs Unix (file modes, links, FIFOs, an errno, and the
/// sync, read at the durability seam) runs there alone.
#[cfg(test)]
mod look_tests {
    use super::reported_create_tests::{entries, workspace};
    #[cfg(unix)]
    use super::reported_write_tests::{node, watch};
    use super::*;
    #[cfg(unix)]
    use crate::fs_ops::durability_hooks::Op;
    use crate::look_hooks;
    use crate::LookedFile;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;
    #[cfg(unix)]
    use std::path::PathBuf;

    /// Puts a directory's mode back when it drops.
    #[cfg(unix)]
    pub(super) struct ModeGuard(pub(super) PathBuf, pub(super) u32);

    #[cfg(unix)]
    impl Drop for ModeGuard {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
        }
    }

    fn present(look: Look) -> LookedFile {
        match look {
            Look::Present(looked) => looked,
            other => panic!("not present: {other:?}"),
        }
    }

    #[cfg(unix)]
    pub(super) fn mkfifo(path: &Path) -> std::io::Result<()> {
        use std::os::unix::ffi::OsStrExt as _;
        let path =
            std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
        // SAFETY: `path` is a NUL-terminated string that outlives the call.
        if unsafe { libc::mkfifo(path.as_ptr(), 0o600) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    /// A missing file, and a file whose folder is missing, are absent.
    #[test]
    fn a_look_at_a_missing_file_or_folder_is_absent() {
        let (_cfg, _root, workspace) = workspace();
        for rel in ["a.md", "nope/a.md"] {
            let look = workspace.look(rel);
            assert!(
                matches!(look, Look::Absent(ChanError::NotFound(_))),
                "{rel}: {look:?}"
            );
        }
    }

    /// A stat that answers a permission error, and a folder on the way
    /// that cannot be opened, cannot be read: neither is absent nor no look.
    #[cfg(unix)]
    #[test]
    fn a_look_that_meets_a_permission_error_cannot_read() {
        let (_cfg, root, workspace) = workspace();
        let locked = root.path().join("locked");
        std::fs::create_dir_all(locked.join("sub")).unwrap();
        std::fs::write(locked.join("a.md"), "x").unwrap();
        std::fs::write(locked.join("sub/a.md"), "x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let _restore = ModeGuard(locked.clone(), 0o755);
        if std::fs::read_dir(&locked).is_ok() {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        for rel in ["locked/a.md", "locked/sub/a.md"] {
            let look = workspace.look(rel);
            assert!(matches!(look, Look::CannotBeRead { .. }), "{rel}: {look:?}");
        }
    }

    /// A symlink, to a file or dangling, a directory and a FIFO at the name
    /// cannot be read, and the look at the FIFO returns at once.
    #[cfg(unix)]
    #[test]
    fn a_look_at_a_link_a_folder_or_a_fifo_cannot_read() {
        let (_cfg, root, workspace) = workspace();
        std::fs::write(root.path().join("target.md"), "x").unwrap();
        std::os::unix::fs::symlink("target.md", root.path().join("link.md")).unwrap();
        std::os::unix::fs::symlink("gone.md", root.path().join("dangling.md")).unwrap();
        std::fs::create_dir(root.path().join("dir.md")).unwrap();
        mkfifo(&root.path().join("fifo.md")).unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        let looker = std::thread::spawn({
            let workspace = Arc::clone(&workspace);
            move || {
                for rel in ["link.md", "dangling.md", "dir.md", "fifo.md"] {
                    let _ = sent.send((rel, format!("{:?}", workspace.look(rel))));
                }
            }
        });
        for _ in 0..4 {
            let (rel, look) = received
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("the look returned within its bound");
            assert!(look.starts_with("CannotBeRead"), "{rel}: {look}");
        }
        looker.join().unwrap();
    }

    /// A write to the file between the look's two stats, after every byte
    /// was read, is no look. The write waits for the file system's clock to
    /// pass the file's times, so it moves them however coarse that clock.
    #[test]
    fn a_look_whose_file_is_written_between_its_stats_is_no_look() {
        let (_cfg, root, workspace) = workspace();
        let file = root.path().join("a.md");
        std::fs::write(&file, "before").unwrap();
        let wrote = Arc::new(AtomicBool::new(false));
        let _hook = look_hooks::before_second_stat(&workspace.root().join("a.md"), {
            let wrote = Arc::clone(&wrote);
            move || {
                use std::io::Write as _;
                wait_until_writes_are_stamped_after(&file);
                let mut same_length = std::fs::OpenOptions::new().write(true).open(&file)?;
                same_length.write_all(b"BEFORE")?;
                wrote.store(true, Ordering::SeqCst);
                Ok(())
            }
        });
        let look = workspace.look("a.md");
        assert!(wrote.load(Ordering::SeqCst), "the write did not run");
        assert!(matches!(look, Look::NoLook(_)), "{look:?}");
    }

    /// A write of the same length between the look's two stats, after every
    /// byte was read, with the file's modification time put back, is no
    /// look: the change time the look compares is the one taken before its
    /// first byte was read, on every platform. The write waits for the file
    /// system's clock to pass the file's times, so it moves the change time
    /// however coarse that clock.
    #[test]
    fn a_look_whose_file_is_rewritten_with_its_time_put_back_is_no_look() {
        let (_cfg, root, workspace) = workspace();
        let file = root.path().join("a.md");
        std::fs::write(&file, "before").unwrap();
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        let wrote = Arc::new(AtomicBool::new(false));
        let _hook = look_hooks::before_second_stat(&workspace.root().join("a.md"), {
            let (file, wrote) = (file.clone(), Arc::clone(&wrote));
            move || {
                use std::io::Write as _;
                wait_until_writes_are_stamped_after(&file);
                let mut same_length = std::fs::OpenOptions::new().write(true).open(&file)?;
                same_length.write_all(b"BEFORE")?;
                same_length.set_modified(modified)?;
                wrote.store(true, Ordering::SeqCst);
                Ok(())
            }
        });

        let look = workspace.look("a.md");

        assert!(wrote.load(Ordering::SeqCst), "the write did not run");
        let now = std::fs::metadata(&file).unwrap();
        assert_eq!(
            (now.len(), now.modified().unwrap()),
            (6, modified),
            "the length and the modification time are put back"
        );
        assert!(matches!(look, Look::NoLook(_)), "{look:?}");
    }

    /// Once the wait for the file system's clock returns, a file written is
    /// stamped later than the target, in its modification time and, where
    /// the standard library reads one, its change time, and no probe is
    /// left: for a target just written, one whose modification time is set
    /// back, and one whose modification time is ahead of the clock, as a
    /// clock that ticks coarser than the test leaves a file it just stamped.
    #[test]
    fn a_file_written_once_the_clock_wait_returns_is_stamped_later_than_its_target() {
        use std::time::{Duration, SystemTime, UNIX_EPOCH};
        let root = tempfile::tempdir().unwrap();
        let (target, written) = (root.path().join("a.md"), root.path().join("b.md"));
        for case in ["just written", "set back", "ahead of the clock"] {
            std::fs::write(&target, "before").unwrap();
            let set = match case {
                "set back" => Some(UNIX_EPOCH + Duration::from_secs(946_684_800)),
                "ahead of the clock" => Some(SystemTime::now() + Duration::from_millis(200)),
                _ => None,
            };
            if let Some(set) = set {
                std::fs::File::options()
                    .write(true)
                    .open(&target)
                    .unwrap()
                    .set_modified(set)
                    .unwrap();
            }
            let before = std::fs::metadata(&target).unwrap();

            wait_until_writes_are_stamped_after(&target);
            std::fs::write(&written, "after").unwrap();

            let after = std::fs::metadata(&written).unwrap();
            let (now, then) = (after.modified().unwrap(), before.modified().unwrap());
            assert!(
                now > then,
                "{case}: modified at {now:?}, not after {then:?}"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                let changed = |meta: &std::fs::Metadata| (meta.ctime(), meta.ctime_nsec());
                let (now, then) = (changed(&after), changed(&before));
                assert!(now > then, "{case}: changed at {now:?}, not after {then:?}");
            }
            assert_eq!(
                entries(root.path()),
                ["a.md", "b.md"],
                "{case}: the probe is removed"
            );
            std::fs::remove_file(&written).unwrap();
        }
    }

    /// A stat of the look's handle that fails with a transport errno is no
    /// look.
    #[cfg(unix)]
    #[test]
    fn a_look_whose_stat_meets_a_transport_failure_is_no_look() {
        let (_cfg, root, workspace) = workspace();
        std::fs::write(root.path().join("a.md"), "x").unwrap();
        let failed = Arc::new(AtomicBool::new(false));
        let _hook = look_hooks::before_first_stat(&workspace.root().join("a.md"), {
            let failed = Arc::clone(&failed);
            move || {
                failed.store(true, Ordering::SeqCst);
                Err(std::io::Error::from_raw_os_error(libc::ESTALE))
            }
        });
        let look = workspace.look("a.md");
        assert!(
            failed.load(Ordering::SeqCst),
            "the failure was not injected"
        );
        assert!(matches!(look, Look::NoLook(_)), "{look:?}");
    }

    /// Under a transfer ceiling of 1024 bytes, a text of 3 MiB, over the
    /// text write limit, that a write rewrote at its size is looked at whole
    /// and its look is synced: the ceiling bounds transfers, not a look. An
    /// upload over the ceiling is still refused.
    #[test]
    fn a_look_reads_a_text_over_the_transfer_ceiling() {
        let (_cfg, root, workspace) = super::tests::fixture_with_transfer_cap(1024);
        let size = 3 * 1024 * 1024;
        assert!(size > TEXT_WRITE_LIMIT as usize);
        std::fs::write(root.path().join("big.md"), "a".repeat(size)).unwrap();
        let rewritten = "b".repeat(size);
        workspace.write_text("big.md", &rewritten).unwrap();

        let looked = present(workspace.look("big.md"));

        assert_eq!(looked.bytes(), rewritten.as_bytes());
        looked.sync_as_read().unwrap();
        let refused = workspace
            .write_bytes("upload.bin", &[0u8; 2048])
            .unwrap_err();
        assert!(
            matches!(refused, ChanError::WriteTooLarge { limit: 1024, .. }),
            "{refused:?}"
        );
    }

    /// A present file answers its raw bytes, their SHA-256 and its stat,
    /// bytes that are not UTF-8 included.
    #[test]
    fn a_look_at_a_file_reads_it_whole() {
        use sha2::{Digest, Sha256};
        let (_cfg, root, workspace) = workspace();
        let cases: [(&str, &[u8]); 2] =
            [("a.md", b"hello\r\nworld"), ("raw.md", &[0xff, 0xfe, b'a'])];
        for (rel, bytes) in cases {
            std::fs::write(root.path().join(rel), bytes).unwrap();
            let looked = present(workspace.look(rel));
            let sha256: [u8; 32] = Sha256::digest(bytes).into();
            assert_eq!(
                (looked.bytes(), looked.sha256(), looked.stat()),
                (bytes, sha256, &workspace.stat(rel).unwrap()),
                "{rel}"
            );
        }
    }

    /// Syncing what was read syncs the file through its handle, then its
    /// folder, then each folder up to the root.
    #[cfg(unix)]
    #[test]
    fn syncing_what_was_read_syncs_the_file_then_each_folder_up_to_the_root() {
        let (_cfg, root, workspace) = workspace();
        let (a, b) = (root.path().join("a"), root.path().join("a/b"));
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(b.join("c.md"), "mine").unwrap();
        let looked = present(workspace.look("a/b/c.md"));
        let seen = watch(|_| Ok(()));
        looked.sync_as_read().unwrap();
        let ops = seen.ops();
        drop(seen);
        assert_eq!(
            ops,
            vec![
                Op::SyncFile(node(&b.join("c.md"))),
                Op::SyncDir(node(&b)),
                Op::SyncDir(node(&a)),
                Op::SyncDir(node(root.path())),
            ]
        );
    }

    /// Another file renamed over the name after the look: the sync fails,
    /// and the file it synced is the one that was read.
    #[cfg(unix)]
    #[test]
    fn syncing_what_was_read_fails_once_another_file_has_its_name() {
        let (_cfg, root, workspace) = workspace();
        let file = root.path().join("a.md");
        std::fs::write(&file, "mine").unwrap();
        let looked = present(workspace.look("a.md"));
        let read = node(&file);
        std::fs::write(root.path().join("theirs"), "theirs").unwrap();
        std::fs::rename(root.path().join("theirs"), &file).unwrap();
        let seen = watch(|_| Ok(()));
        let synced = looked.sync_as_read();
        let files: Vec<Op> = seen
            .ops()
            .into_iter()
            .filter(|op| matches!(op, Op::SyncFile(_)))
            .collect();
        drop(seen);
        assert!(synced.is_err(), "{synced:?}");
        assert_eq!(files, vec![Op::SyncFile(read)]);
    }

    /// The file written in place after the look: the sync fails.
    #[cfg(unix)]
    #[test]
    fn syncing_what_was_read_fails_once_the_file_was_written() {
        use std::io::Write as _;
        let (_cfg, root, workspace) = workspace();
        let file = root.path().join("a.md");
        std::fs::write(&file, "mine").unwrap();
        let looked = present(workspace.look("a.md"));
        std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap()
            .write_all(b" and more")
            .unwrap();
        let synced = looked.sync_as_read();
        assert!(
            matches!(&synced, Err(error) if error.to_string().contains("written since it was read")),
            "{synced:?}"
        );
    }

    #[cfg(unix)]
    fn assert_no_longer_named(synced: &Result<()>, case: &str) {
        assert!(
            matches!(synced, Err(error) if error.to_string().contains("no longer names the file")),
            "{case}: {synced:?}"
        );
    }

    /// The look's folder moved to another name under the root after the
    /// look, and a new folder holding a new file made at its path: the sync
    /// fails, since the path no longer names the file that was read.
    #[cfg(unix)]
    #[test]
    fn syncing_what_was_read_fails_once_its_folder_is_replaced_at_its_path() {
        let (_cfg, root, workspace) = workspace();
        let a = root.path().join("a");
        std::fs::create_dir(&a).unwrap();
        std::fs::write(a.join("doc.md"), "mine").unwrap();
        let looked = present(workspace.look("a/doc.md"));
        std::fs::rename(&a, root.path().join("old")).unwrap();
        std::fs::create_dir(&a).unwrap();
        std::fs::write(a.join("doc.md"), "theirs").unwrap();

        let synced = looked.sync_as_read();

        assert_no_longer_named(&synced, "the folder");
    }

    /// A folder two levels above the file replaced at its path after the
    /// look, by a new folder holding a new folder and file, or by a new
    /// folder into which the folder that was read is moved whole: the sync
    /// fails either way.
    #[cfg(unix)]
    #[test]
    fn syncing_what_was_read_fails_once_a_folder_above_is_replaced_at_its_path() {
        for moved_back in [false, true] {
            let case = format!("the folder read moved into the new one: {moved_back}");
            let (_cfg, root, workspace) = workspace();
            let (a, old) = (root.path().join("a"), root.path().join("old"));
            std::fs::create_dir_all(a.join("b")).unwrap();
            std::fs::write(a.join("b/doc.md"), "mine").unwrap();
            let looked = present(workspace.look("a/b/doc.md"));
            std::fs::rename(&a, &old).unwrap();
            std::fs::create_dir(&a).unwrap();
            if moved_back {
                std::fs::rename(old.join("b"), a.join("b")).unwrap();
            } else {
                std::fs::create_dir(a.join("b")).unwrap();
                std::fs::write(a.join("b/doc.md"), "theirs").unwrap();
            }

            let synced = looked.sync_as_read();

            assert_no_longer_named(&synced, &case);
        }
    }

    /// The workspace's root moved away after the look and a new directory
    /// holding a new file made at its path: the sync fails.
    #[cfg(unix)]
    #[test]
    fn syncing_what_was_read_fails_once_the_root_is_replaced_at_its_path() {
        let (_cfg, root, workspace) = workspace();
        std::fs::write(root.path().join("doc.md"), "mine").unwrap();
        let looked = present(workspace.look("doc.md"));
        let moved = tempfile::TempDir::new().unwrap();
        let away = moved.path().join("root");
        std::fs::rename(root.path(), &away).unwrap();
        std::fs::create_dir(root.path()).unwrap();
        std::fs::write(root.path().join("doc.md"), "theirs").unwrap();

        let synced = looked.sync_as_read();

        assert_no_longer_named(&synced, "the root");
    }

    /// A file looked at through a symlinked folder under the root, nothing
    /// changed since: its sync succeeds, and the folders synced are the
    /// ones the file really lies in, up to the root.
    #[cfg(unix)]
    #[test]
    fn syncing_what_was_read_through_a_linked_folder_syncs_the_real_folders() {
        let (_cfg, root, workspace) = workspace();
        let (real, sub) = (root.path().join("real"), root.path().join("real/sub"));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("doc.md"), "mine").unwrap();
        std::os::unix::fs::symlink("real/sub", root.path().join("link")).unwrap();
        let looked = present(workspace.look("link/doc.md"));
        let seen = watch(|_| Ok(()));

        let synced = looked.sync_as_read();

        let ops = seen.ops();
        drop(seen);
        assert!(synced.is_ok(), "{synced:?}");
        assert_eq!(
            ops,
            vec![
                Op::SyncFile(node(&sub.join("doc.md"))),
                Op::SyncDir(node(&sub)),
                Op::SyncDir(node(&real)),
                Op::SyncDir(node(root.path())),
            ]
        );
    }

    /// The link the look went through pointed at another folder, holding a
    /// file of the same name, after the look: the sync fails.
    #[cfg(unix)]
    #[test]
    fn syncing_what_was_read_fails_once_its_link_leads_to_another_folder() {
        let (_cfg, root, workspace) = workspace();
        let (sub, other) = (root.path().join("real/sub"), root.path().join("other"));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::write(sub.join("doc.md"), "mine").unwrap();
        std::fs::write(other.join("doc.md"), "theirs").unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink("real/sub", &link).unwrap();
        let looked = present(workspace.look("link/doc.md"));
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("other", &link).unwrap();

        let synced = looked.sync_as_read();

        assert_no_longer_named(&synced, "the link repointed");
    }

    /// The folder a link leads to replaced at its own path after the look,
    /// by a new folder holding a new file: the sync through the link fails.
    #[cfg(unix)]
    #[test]
    fn syncing_what_was_read_fails_once_its_linked_folders_target_is_replaced_at_its_path() {
        let (_cfg, root, workspace) = workspace();
        let sub = root.path().join("real/sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("doc.md"), "mine").unwrap();
        std::os::unix::fs::symlink("real/sub", root.path().join("link")).unwrap();
        let looked = present(workspace.look("link/doc.md"));
        std::fs::rename(&sub, root.path().join("real/old")).unwrap();
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("doc.md"), "theirs").unwrap();

        let synced = looked.sync_as_read();

        assert_no_longer_named(&synced, "the link's target replaced");
    }

    /// A workspace whose registered root path runs through a link, its
    /// parent moved away and linked back after the registration: a look
    /// under it syncs.
    #[cfg(unix)]
    #[test]
    fn syncing_what_was_read_under_a_root_registered_through_a_link_succeeds() {
        let cfg = tempfile::TempDir::new().unwrap();
        let holder = tempfile::TempDir::new().unwrap();
        let library = crate::Library::open_at(cfg.path().join("config.toml")).unwrap();
        let parent = holder.path().join("parent");
        std::fs::create_dir_all(parent.join("ws")).unwrap();
        let row = library.register_workspace(&parent.join("ws")).unwrap();
        let moved = holder.path().join("moved");
        std::fs::rename(&parent, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &parent).unwrap();
        let workspace = library.open_workspace(&parent.join("ws")).unwrap();
        assert_eq!(workspace.root(), row.root_path.as_path());
        assert_ne!(
            std::fs::canonicalize(workspace.root()).unwrap(),
            workspace.root(),
            "the registered root runs through a link"
        );
        std::fs::write(moved.join("ws/doc.md"), "mine").unwrap();
        let looked = present(workspace.look("doc.md"));

        let synced = looked.sync_as_read();

        assert!(synced.is_ok(), "{synced:?}");
    }

    /// A folder of the climb whose sync fails: the sync of what was read
    /// fails.
    #[cfg(unix)]
    #[test]
    fn syncing_what_was_read_fails_when_a_folder_above_fails_to_sync() {
        let (_cfg, root, workspace) = workspace();
        let a = root.path().join("a");
        std::fs::create_dir_all(a.join("b")).unwrap();
        std::fs::write(a.join("b/c.md"), "mine").unwrap();
        let looked = present(workspace.look("a/b/c.md"));
        let failing = Op::SyncDir(node(&a));
        let seen = watch(move |op| {
            if *op == failing {
                return Err(std::io::Error::other(
                    "injected sync failure above the folder",
                ));
            }
            Ok(())
        });
        let synced = looked.sync_as_read();
        drop(seen);
        assert!(
            matches!(&synced, Err(error) if error.to_string().contains("injected sync failure above")),
            "{synced:?}"
        );
    }
}

/// A side's look ([`Workspace::classify_side`]) and its reclassification by
/// metadata ([`DiskSide::reclassify`]), held against the editable-text read
/// with its stat ([`Workspace::read_text_with_stat`]), whose failure's words
/// name a side that is not text, and against the read counts
/// ([`crate::read_counts`]), which show what each call opened and read.
#[cfg(test)]
mod classify_side_tests {
    use super::reported_create_tests::workspace;
    use super::*;
    use crate::rooted_fs::{PastSide, ReadSide};
    use crate::{look_hooks, read_counts};

    /// What one call added to the read counts of a file.
    #[derive(Debug, Default, PartialEq, Eq)]
    struct Counts {
        opens: u64,
        bytes: u64,
        whole: u64,
        sniffs: u64,
    }

    impl Counts {
        fn of(path: &Path) -> Self {
            Self {
                opens: read_counts::side_opens(path),
                bytes: read_counts::side_bytes(path),
                whole: read_counts::whole_reads(path),
                sniffs: read_counts::sniff_reads(path),
            }
        }
    }

    /// `call`'s answer, and what it added to the read counts of `rel`'s
    /// file.
    fn counted<T>(workspace: &Workspace, rel: &str, call: impl FnOnce() -> T) -> (T, Counts) {
        let path = workspace.root().join(rel);
        let before = Counts::of(&path);
        let answer = call();
        let after = Counts::of(&path);
        let counts = Counts {
            opens: after.opens - before.opens,
            bytes: after.bytes - before.bytes,
            whole: after.whole - before.whole,
            sniffs: after.sniffs - before.sniffs,
        };
        (answer, counts)
    }

    /// The words the editable-text read with its stat fails `rel` with.
    fn text_read_words(workspace: &Workspace, rel: &str) -> String {
        match workspace.read_text_with_stat(rel) {
            Err(error) => error.to_string(),
            Ok(_) => panic!("the text read of {rel} succeeded"),
        }
    }

    fn words(side: &DiskSide) -> Option<String> {
        side.words().map(ToString::to_string)
    }

    fn within(side: DiskSide) -> ReadSide {
        match side {
            DiskSide::Within(read) => read,
            other => panic!("not within the bound: {other:?}"),
        }
    }

    fn past(side: DiskSide) -> PastSide {
        match side {
            DiskSide::Past(past) => past,
            other => panic!("not past the bound: {other:?}"),
        }
    }

    fn refused(answer: Reclassified) -> ChanError {
        match answer {
            Reclassified::Refused(error) => error,
            Reclassified::File => panic!("a regular file where none is"),
        }
    }

    /// Write `prefix` at `path` and extend the file to `len` bytes without
    /// writing the rest, so a file past the look's bound costs no disk.
    fn write_sparse(path: &Path, prefix: &[u8], len: u64) {
        std::fs::write(path, prefix).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(len)
            .unwrap();
    }

    /// A regular file within the look's bound is read whole through one
    /// open: its raw bytes, their length and SHA-256 and its stat, with no
    /// words for a UTF-8 text.
    #[test]
    fn a_side_within_the_bound_is_read_whole_through_one_open() {
        use sha2::{Digest, Sha256};
        let (_cfg, root, workspace) = workspace();
        let text = "hello\r\nworld\n";
        std::fs::write(root.path().join("a.md"), text).unwrap();

        let (side, counts) = counted(&workspace, "a.md", || workspace.classify_side("a.md"));

        let len = text.len() as u64;
        assert_eq!(
            counts,
            Counts {
                opens: 1,
                bytes: len,
                ..Counts::default()
            },
            "{side:?}"
        );
        let sha256: [u8; 32] = Sha256::digest(text).into();
        assert_eq!(side.raw(), Some((len, sha256)), "{side:?}");
        assert_eq!(side.stat(), Some(&workspace.stat("a.md").unwrap()));
        assert_eq!(words(&side), None);
        assert_eq!(within(side).looked().bytes(), text.as_bytes());
    }

    /// A side that is not UTF-8 text is named by the words the editable-text
    /// read with its stat fails it with, taken from the bytes its one open
    /// read: bytes that are not UTF-8 at a name typed as text, binary first
    /// bytes at a name typed as nothing (`NotEditableText`), and at such a
    /// name a text by its first `TEXT_SNIFF_BYTES` whose last byte is not
    /// UTF-8.
    #[test]
    fn a_side_that_is_not_text_is_named_by_the_text_reads_words() {
        let (_cfg, root, workspace) = workspace();
        let mut sniffed_as_text = vec![b'a'; fs_ops::TEXT_SNIFF_BYTES];
        sniffed_as_text.push(0xff);
        let cases: [(&str, Vec<u8>); 3] = [
            ("raw.md", vec![0xff, 0xfe, b'a']),
            ("blob.weird", vec![b'o', b'k', 0, 0xff]),
            ("app.service", sniffed_as_text),
        ];
        for (rel, bytes) in cases {
            std::fs::write(root.path().join(rel), &bytes).unwrap();

            let (side, counts) = counted(&workspace, rel, || workspace.classify_side(rel));

            assert_eq!(
                counts,
                Counts {
                    opens: 1,
                    bytes: bytes.len() as u64,
                    ..Counts::default()
                },
                "{rel}: {side:?}"
            );
            assert_eq!(
                words(&side),
                Some(text_read_words(&workspace, rel)),
                "{rel}: {side:?}"
            );
            assert!(matches!(side, DiskSide::Within(_)), "{rel}: {side:?}");
        }
        let side = workspace.classify_side("blob.weird");
        assert!(
            matches!(within(side).words(), Some(ChanError::NotEditableText(rel)) if rel == "blob.weird")
        );
    }

    /// A regular file one byte past the look's bound is opened and not read:
    /// no byte is counted, it is named by its stat and the fixed words, and
    /// the answer keeps its handle, which reads the file's first bytes, and
    /// its identity. The name holds that identity until a rewrite in place
    /// of the same length moves the file's change time, its modification
    /// time put back; looked at again, it holds until the file is renamed
    /// away and another is put at the name.
    #[test]
    fn a_side_past_the_bound_is_opened_and_kept_unread() {
        let (_cfg, root, workspace) = workspace();
        let file = root.path().join("big.md");
        let len = RECOVERY_RECORD_LIMIT + 1;
        write_sparse(&file, b"hello", len);

        let (side, counts) = counted(&workspace, "big.md", || workspace.classify_side("big.md"));

        assert_eq!(
            counts,
            Counts {
                opens: 1,
                ..Counts::default()
            },
            "{side:?}"
        );
        assert_eq!(
            words(&side).as_deref(),
            Some("larger than the look's bound")
        );
        assert_eq!(side.raw(), None);
        assert_eq!(side.stat().map(|stat| stat.size), Some(len));
        let kept = past(side);
        let mut first = [0u8; 5];
        let got = fs_ops::read_at(kept.file(), &mut first, 0).unwrap();
        assert_eq!(&first[..got], b"hello");
        assert!(kept.still_named().unwrap());

        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        wait_until_writes_are_stamped_after(&file);
        {
            use std::io::Write as _;
            let mut rewrite = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
            rewrite.write_all(b"HELLO").unwrap();
            rewrite.set_modified(modified).unwrap();
        }
        let rewritten = std::fs::metadata(&file).unwrap();
        assert_eq!(
            (rewritten.len(), rewritten.modified().unwrap()),
            (len, modified)
        );
        assert!(
            !kept.still_named().unwrap(),
            "a rewrite in place moved the change time"
        );

        let again = past(workspace.classify_side("big.md"));
        assert!(again.still_named().unwrap());
        std::fs::rename(&file, root.path().join("moved.md")).unwrap();
        write_sparse(&file, b"hello", len);
        assert!(!again.still_named().unwrap(), "another file has the name");
    }

    /// A side's judgment is the file its look opened, taken from that
    /// handle, never from an open of the name after the look: a file renamed
    /// onto the name after the look is not the judged file, and the file
    /// left alone is.
    #[test]
    fn a_sides_judgment_is_the_file_its_look_opened() {
        let (_cfg, root, workspace) = workspace();
        std::fs::write(root.path().join("a.md"), "one").unwrap();
        std::fs::write(root.path().join("b.md"), "two").unwrap();
        std::fs::write(root.path().join("kept.md"), "kept").unwrap();
        let renamed_over = within(workspace.classify_side("a.md"));
        let left_alone = within(workspace.classify_side("kept.md"));
        std::fs::rename(root.path().join("b.md"), root.path().join("a.md")).unwrap();

        let judged = renamed_over.judgment().unwrap();
        assert_eq!(
            workspace.judged_look("a.md", &judged).unwrap(),
            JudgedLook::Moved
        );
        let judged = left_alone.judgment().unwrap();
        let live = workspace.judged_look("kept.md", &judged).unwrap();
        assert!(matches!(live, JudgedLook::Live { .. }), "{live:?}");
    }

    /// What is not a regular file is refused from its metadata, nothing
    /// opened, with the words the editable-text read with its stat refuses
    /// it with: a directory at a name typed as text and at one typed as
    /// nothing, and on Unix a symlink and a FIFO at each kind of name.
    #[test]
    fn a_side_that_is_no_regular_file_is_refused_unopened_with_the_text_reads_words() {
        let (_cfg, root, workspace) = workspace();
        let refused_unopened = |rel: &str| {
            let (side, counts) = counted(&workspace, rel, || workspace.classify_side(rel));

            assert_eq!(counts, Counts::default(), "{rel}: {side:?}");
            assert!(
                matches!(side, DiskSide::Refused { stat: Some(_), .. }),
                "{rel}: {side:?}"
            );
            assert_eq!(
                words(&side),
                Some(text_read_words(&workspace, rel)),
                "{rel}"
            );
        };
        std::fs::create_dir(root.path().join("dir.md")).unwrap();
        std::fs::create_dir(root.path().join("notes")).unwrap();
        for rel in ["dir.md", "notes"] {
            refused_unopened(rel);
        }
        #[cfg(unix)]
        {
            std::fs::write(root.path().join("target.md"), "x").unwrap();
            std::os::unix::fs::symlink("target.md", root.path().join("link.md")).unwrap();
            super::look_tests::mkfifo(&root.path().join("fifo.md")).unwrap();
            super::look_tests::mkfifo(&root.path().join("pipe")).unwrap();
            for rel in ["link.md", "fifo.md", "pipe"] {
                refused_unopened(rel);
            }
        }
    }

    /// A regular file whose open is refused for its permissions is
    /// inaccessible, with its stat and the words the editable-text read with
    /// its stat fails it with: the open's failure at a name typed as text,
    /// and `NotEditableText` at one typed as nothing, whose sniff cannot
    /// open it either.
    #[cfg(unix)]
    #[test]
    fn a_side_whose_open_is_refused_is_inaccessible_with_the_text_reads_words() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_cfg, root, workspace) = workspace();
        let rels = ["locked.md", "locked.service"];
        for rel in rels {
            let file = root.path().join(rel);
            std::fs::write(&file, "x").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        if std::fs::File::open(root.path().join("locked.md")).is_ok() {
            eprintln!("SKIPPED: this process opens a 0o000 file");
            return;
        }
        for rel in rels {
            let side = workspace.classify_side(rel);

            assert!(
                matches!(side, DiskSide::Inaccessible { .. }),
                "{rel}: {side:?}"
            );
            assert_eq!(
                words(&side),
                Some(text_read_words(&workspace, rel)),
                "{rel}"
            );
        }
    }

    /// A write to the file between the side's two looks at its identity,
    /// after every byte was read, is no look, as it is for the look
    /// ([`Workspace::look`]): no answer holds bytes of two files. The write
    /// waits for the file system's clock to pass the file's times, so it
    /// moves them however coarse that clock.
    #[test]
    fn a_side_written_between_its_stats_is_no_look() {
        let (_cfg, root, workspace) = workspace();
        let file = root.path().join("a.md");
        std::fs::write(&file, "before").unwrap();
        let wrote = Arc::new(AtomicBool::new(false));
        let _hook = look_hooks::before_second_stat(&workspace.root().join("a.md"), {
            let wrote = Arc::clone(&wrote);
            move || {
                use std::io::Write as _;
                wait_until_writes_are_stamped_after(&file);
                let mut same_length = std::fs::OpenOptions::new().write(true).open(&file)?;
                same_length.write_all(b"BEFORE")?;
                wrote.store(true, Ordering::SeqCst);
                Ok(())
            }
        });

        let side = workspace.classify_side("a.md");

        assert!(wrote.load(Ordering::SeqCst), "the write did not run");
        assert!(matches!(side, DiskSide::NoLook(_)), "{side:?}");
    }

    /// A reclassification by metadata opens and reads nothing. A regular
    /// file put at the path is a regular file whatever its name, size or
    /// bytes: 8 KiB of binary bytes at a name typed as nothing, and a sparse
    /// 51 MiB file. A directory is refused with the words the editable-text
    /// read with its stat refuses it with: `SpecialFile` of kind
    /// `directory` at a name typed as text, `NotEditableText` at one typed
    /// as nothing.
    #[test]
    fn a_reclassification_by_metadata_opens_and_reads_nothing() {
        let (_cfg, root, workspace) = workspace();
        std::fs::write(root.path().join("app.service"), vec![0u8; 8 * 1024]).unwrap();
        write_sparse(&root.path().join("big.md"), b"hello", 51 * 1024 * 1024);
        for rel in ["app.service", "big.md"] {
            let (answer, counts) =
                counted(&workspace, rel, || DiskSide::reclassify(&workspace, rel));

            assert_eq!(counts, Counts::default(), "{rel}: {answer:?}");
            assert!(matches!(answer, Reclassified::File), "{rel}: {answer:?}");
        }

        std::fs::create_dir(root.path().join("dir.md")).unwrap();
        std::fs::create_dir(root.path().join("notes")).unwrap();
        for rel in ["dir.md", "notes"] {
            let (answer, counts) =
                counted(&workspace, rel, || DiskSide::reclassify(&workspace, rel));

            assert_eq!(counts, Counts::default(), "{rel}: {answer:?}");
            let error = refused(answer);
            assert_eq!(error.to_string(), text_read_words(&workspace, rel), "{rel}");
            match rel {
                "dir.md" => assert!(
                    matches!(
                        &error,
                        ChanError::SpecialFile { kind, path }
                            if kind == "directory" && path == Path::new("dir.md")
                    ),
                    "{error:?}"
                ),
                _ => assert!(
                    matches!(&error, ChanError::NotEditableText(rel) if rel == "notes"),
                    "{error:?}"
                ),
            }
        }
    }

    /// The read counts count what reads a file: the editable-text read with
    /// its stat over a text at a name typed as text counts one whole read
    /// and no sniff, and the text sniff over a file at a name typed as
    /// nothing counts one sniff.
    #[test]
    fn the_read_counts_count_a_whole_read_and_a_sniff() {
        let (_cfg, root, workspace) = workspace();
        std::fs::write(root.path().join("a.md"), "text").unwrap();
        std::fs::write(root.path().join("app.service"), "[Unit]\n").unwrap();

        let (read, counts) = counted(&workspace, "a.md", || workspace.read_text_with_stat("a.md"));
        assert_eq!(read.unwrap().0, "text");
        assert_eq!(
            counts,
            Counts {
                whole: 1,
                ..Counts::default()
            }
        );

        let (sniffed, counts) = counted(&workspace, "app.service", || {
            workspace.sniff_is_text("app.service")
        });
        assert!(sniffed);
        assert_eq!(
            counts,
            Counts {
                sniffs: 1,
                ..Counts::default()
            }
        );
    }
}

#[cfg(test)]
mod recovered_original_tests {
    use super::reported_create_tests::{entries, workspace};
    use super::*;
    use crate::recovered_original_hooks::{self, Step};
    use crate::{RecoveredDraft, StagedOriginal};
    use sha2::{Digest, Sha256};
    use std::sync::mpsc;
    use std::time::Duration;

    const NOTE: &str = "Kept from `notes/a.md` when its conflict was resolved.";

    fn sha256(bytes: &[u8]) -> [u8; 32] {
        Sha256::digest(bytes).into()
    }

    fn hex(hash: [u8; 32]) -> String {
        use std::fmt::Write as _;
        hash.iter()
            .fold(String::with_capacity(64), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            })
    }

    /// The length and SHA-256 of the file at `path`, read in chunks.
    fn digest_of_file(path: &Path) -> (u64, [u8; 32]) {
        use std::io::Read;
        let mut file = std::fs::File::open(path).unwrap();
        let mut digest = Sha256::new();
        let mut chunk = vec![0u8; BINARY_STREAM_CHUNK_SIZE];
        let mut len = 0u64;
        loop {
            let got = file.read(&mut chunk).unwrap();
            if got == 0 {
                break;
            }
            digest.update(&chunk[..got]);
            len += got as u64;
        }
        (len, digest.finalize().into())
    }

    /// Write `prefix` at `path` and extend the file to `len` bytes without
    /// writing the rest, so a file past the look's bound costs no disk.
    fn write_sparse(path: &Path, prefix: &[u8], len: u64) {
        std::fs::write(path, prefix).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(len)
            .unwrap();
    }

    /// Write `bytes` over the start of the file at `path`, in place, its
    /// length kept, once a write is stamped later than the file's times.
    fn write_in_place(path: &Path, bytes: &[u8]) {
        use std::io::Write as _;
        wait_until_writes_are_stamped_after(path);
        let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.write_all(bytes).unwrap();
    }

    /// The entries of the workspace's drafts staging directory, none where
    /// it was never made.
    fn staging_entries(workspace: &Workspace) -> Vec<String> {
        let staging = workspace
            .drafts_dir()
            .parent()
            .unwrap()
            .join("drafts-staging");
        if staging.exists() {
            entries(&staging)
        } else {
            Vec::new()
        }
    }

    /// The side at `rel` staged with `note` under the transfer ceiling.
    fn stage(workspace: &Workspace, rel: &str, note: &str) -> StagedOriginal {
        let side = workspace.classify_side(rel);
        workspace
            .stage_recovered_original(&side, note, workspace.transfer_max_bytes())
            .unwrap_or_else(|error| panic!("staging {rel} was refused: {error}"))
    }

    /// A stage streams the file its side's look opened, through that look's
    /// handle, never the name: once the side's folder is renamed away,
    /// which leaves the side's file and its times as they were, and a folder
    /// holding another file is renamed onto the side's path, the stage has
    /// the length and SHA-256 of the side's file, for a side past the look's
    /// bound and for one within it.
    #[test]
    fn a_stage_streams_the_file_its_look_opened_whatever_holds_the_name_now() {
        let (_cfg, root, workspace) = workspace();
        for (folder, past) in [("past", true), ("within", false)] {
            let dir = root.path().join(folder);
            std::fs::create_dir(&dir).unwrap();
            let file = dir.join("side.md");
            if past {
                write_sparse(&file, b"the original\n", RECOVERY_RECORD_LIMIT + (1 << 20));
            } else {
                std::fs::write(&file, "the original\n").unwrap();
            }
            let rel = format!("{folder}/side.md");
            let side = workspace.classify_side(&rel);
            assert!(
                matches!(
                    (&side, past),
                    (DiskSide::Past(_), true) | (DiskSide::Within(_), false)
                ),
                "{folder}: {side:?}"
            );
            let moved = root.path().join(format!("{folder}.moved"));
            std::fs::rename(&dir, &moved).unwrap();
            let other = root.path().join(format!("{folder}.other"));
            std::fs::create_dir(&other).unwrap();
            std::fs::write(other.join("side.md"), "another file\n").unwrap();
            std::fs::rename(&other, &dir).unwrap();

            let staged =
                workspace.stage_recovered_original(&side, NOTE, workspace.transfer_max_bytes());

            let staged = match staged {
                Ok(staged) => staged,
                Err(error) => panic!("{folder}: the stage was refused: {error}"),
            };
            assert_eq!(
                (staged.size(), staged.sha256()),
                digest_of_file(&moved.join("side.md")),
                "{folder}: the stage holds the file the look opened"
            );
            assert_ne!(staged.sha256(), sha256(b"another file\n"), "{folder}");
        }
    }

    /// A side written in place while it is streamed, its length kept and
    /// the write landing in bytes already streamed, so the stream's bytes
    /// are still the look's, is refused as changed while it was copied, and
    /// its stage is removed.
    #[test]
    fn a_side_written_in_place_while_it_is_streamed_is_refused_and_its_stage_removed() {
        let (_cfg, root, workspace) = workspace();
        let file = root.path().join("a.md");
        let len = 3 * BINARY_STREAM_CHUNK_SIZE;
        std::fs::write(&file, vec![b'a'; len]).unwrap();
        let side = workspace.classify_side("a.md");
        assert!(matches!(side, DiskSide::Within(_)), "{side:?}");
        let written = file.clone();
        let _hold = recovered_original_hooks::at(&workspace, "a.md", Step::Streamed, move || {
            write_in_place(&written, b"b");
        });

        let refused =
            workspace.stage_recovered_original(&side, NOTE, workspace.transfer_max_bytes());

        assert!(
            matches!(refused, Err(ChanError::WriteConflict { .. })),
            "a side written while it was copied: {refused:?}"
        );
        assert_eq!(staging_entries(&workspace), Vec::<String>::new());
        let now = std::fs::read(&file).unwrap();
        assert_eq!((now.len(), now[0]), (len, b'b'));
    }

    /// A side past the caller's cap, and one that grows while it is
    /// streamed, are too large: nothing is staged, and the side keeps its
    /// length.
    #[test]
    fn a_side_past_the_cap_or_grown_while_it_is_streamed_is_too_large_with_nothing_truncated() {
        let (_cfg, root, workspace) = workspace();
        let big = root.path().join("big.md");
        std::fs::write(&big, "0123456789").unwrap();
        let side = workspace.classify_side("big.md");

        let refused = workspace.stage_recovered_original(&side, NOTE, 4);

        assert!(
            matches!(
                refused,
                Err(ChanError::WriteTooLarge {
                    size: 10,
                    limit: 4,
                    ..
                })
            ),
            "a side past the cap: {refused:?}"
        );
        assert_eq!(staging_entries(&workspace), Vec::<String>::new());
        assert_eq!(std::fs::metadata(&big).unwrap().len(), 10);

        let grown = root.path().join("grown.md");
        std::fs::write(&grown, "abc\n").unwrap();
        let side = workspace.classify_side("grown.md");
        let appended = grown.clone();
        let _hold =
            recovered_original_hooks::at(&workspace, "grown.md", Step::Streamed, move || {
                use std::io::Write as _;
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&appended)
                    .unwrap();
                file.write_all(b"more\n").unwrap();
            });

        let refused =
            workspace.stage_recovered_original(&side, NOTE, workspace.transfer_max_bytes());

        assert!(
            matches!(
                refused,
                Err(ChanError::WriteTooLarge {
                    size: 9,
                    limit: 4,
                    ..
                })
            ),
            "a side grown while it was streamed: {refused:?}"
        );
        assert_eq!(staging_entries(&workspace), Vec::<String>::new());
        assert_eq!(std::fs::read(&grown).unwrap(), b"abc\nmore\n");
    }

    /// A stage holds no lock of the draft store: with a stream held after
    /// its first chunk, a text keep on another thread completes.
    #[test]
    fn a_text_keep_completes_while_an_originals_stream_is_held() {
        let (_cfg, root, workspace) = workspace();
        std::fs::write(root.path().join("a.md"), "the original\n").unwrap();
        let (reached_tx, reached_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let _hold = recovered_original_hooks::at(&workspace, "a.md", Step::Streamed, move || {
            let _ = reached_tx.send(());
            let _ = release_rx.recv();
        });
        let staging = {
            let workspace = workspace.clone();
            std::thread::spawn(move || {
                let side = workspace.classify_side("a.md");
                workspace
                    .stage_recovered_original(&side, NOTE, workspace.transfer_max_bytes())
                    .map(|staged| staged.id().to_string())
            })
        };
        reached_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the stream reached its hold");
        let (kept_tx, kept_rx) = mpsc::channel();
        let keeping = {
            let workspace = workspace.clone();
            std::thread::spawn(move || {
                let _ =
                    kept_tx.send(workspace.keep_recovered_draft("text", "draft.md", "# kept\n"));
            })
        };

        let kept = kept_rx.recv_timeout(Duration::from_secs(10));
        let _ = release_tx.send(());

        let kept = match kept {
            Ok(kept) => kept,
            Err(_) => panic!("the text keep waited behind the held stream"),
        };
        assert!(
            matches!(kept, Ok(RecoveredDraft::Proven { .. })),
            "{kept:?}"
        );
        keeping.join().unwrap();
        let staged = staging.join().unwrap();
        assert!(staged.is_ok(), "{staged:?}");
    }

    /// A staged original publishes whole at a free name by the native
    /// rename: the draft holds the marker with the stage's ID,
    /// `original.bin` byte for byte as the side, and `draft.md` naming it,
    /// the note, its size and its SHA-256; the answer is proven, and no
    /// stage is left.
    #[test]
    fn a_staged_original_publishes_whole_at_a_free_name_by_the_native_rename() {
        let (_cfg, root, workspace) = workspace();
        let bytes = b"\xff\xfenot text\r\n\x00the original\n";
        std::fs::write(root.path().join("blob.bin"), bytes).unwrap();
        let side = workspace.classify_side("blob.bin");
        let staged =
            workspace.stage_recovered_original(&side, NOTE, workspace.transfer_max_bytes());
        let mut staged = match staged {
            Ok(staged) => staged,
            Err(error) => panic!("the stage was refused: {error}"),
        };
        let id = staged.id().to_string();

        let kept = workspace.publish_recovered_original(&mut staged, "blob-original");

        assert!(
            matches!(&kept, Ok(RecoveredDraft::Proven { id: proven }) if *proven == id),
            "{kept:?}"
        );
        let draft = workspace.drafts_dir().join("blob-original");
        assert_eq!(
            entries(&draft),
            [drafts::WORKSPACE_ID_FILE, "draft.md", "original.bin"]
        );
        assert_eq!(
            std::fs::read_to_string(draft.join(drafts::WORKSPACE_ID_FILE)).unwrap(),
            format!("{id}\n")
        );
        assert_eq!(std::fs::read(draft.join("original.bin")).unwrap(), bytes);
        let note = std::fs::read_to_string(draft.join("draft.md")).unwrap();
        for named in [
            "`original.bin`".to_string(),
            NOTE.to_string(),
            format!("{} bytes", bytes.len()),
            hex(sha256(bytes)),
        ] {
            assert!(note.contains(&named), "draft.md names {named}: {note}");
        }
        assert_eq!(staging_entries(&workspace), Vec::<String>::new());
    }

    /// Where the native rename is not there, a publication is unsupported:
    /// nothing is made at the name and the stage is removed.
    #[cfg(unix)]
    #[test]
    fn a_publication_without_the_native_rename_is_unsupported_and_removes_its_stage() {
        let (_cfg, root, workspace) = workspace();
        std::fs::write(root.path().join("a.md"), "the original\n").unwrap();
        let mut staged = stage(&workspace, "a.md", NOTE);
        let _off = recovered_original_hooks::force_no_native(&workspace);

        let refused = workspace.publish_recovered_original(&mut staged, "original");

        assert!(
            matches!(refused, Err(ChanError::NoReplaceUnsupported { .. })),
            "{refused:?}"
        );
        let name = workspace.drafts_dir().join("original");
        assert_eq!(
            std::fs::symlink_metadata(&name)
                .map_err(|error| error.kind())
                .err(),
            Some(std::io::ErrorKind::NotFound),
            "nothing is made at the name"
        );
        assert_eq!(staging_entries(&workspace), Vec::<String>::new());
    }

    /// A name another draft holds refuses the publication as taken, that
    /// draft left as it is, and keeps the stage, which then publishes at
    /// another name.
    #[test]
    fn a_name_taken_by_another_draft_refuses_the_publication_and_keeps_the_stage() {
        let (_cfg, root, workspace) = workspace();
        std::fs::write(root.path().join("a.md"), "the original\n").unwrap();
        workspace
            .create_draft("taken", "draft.md", "someone else's\n")
            .unwrap();
        let mut staged = stage(&workspace, "a.md", NOTE);
        let id = staged.id().to_string();

        let taken = workspace.publish_recovered_original(&mut staged, "taken");

        assert!(
            matches!(&taken, Err(ChanError::PathAlreadyExists(name)) if name == "taken"),
            "{taken:?}"
        );
        let other = workspace.drafts_dir().join("taken");
        assert_eq!(entries(&other), [drafts::WORKSPACE_ID_FILE, "draft.md"]);
        assert_eq!(
            std::fs::read_to_string(other.join("draft.md")).unwrap(),
            "someone else's\n"
        );
        assert_eq!(staging_entries(&workspace).len(), 1, "the stage is kept");

        let kept = workspace.publish_recovered_original(&mut staged, "second");

        assert!(
            matches!(&kept, Ok(RecoveredDraft::Proven { id: proven }) if *proven == id),
            "{kept:?}"
        );
        assert_eq!(
            std::fs::read(workspace.drafts_dir().join("second").join("original.bin")).unwrap(),
            b"the original\n"
        );
        assert_eq!(staging_entries(&workspace), Vec::<String>::new());
    }

    /// A stage of an equal side with the same note publishes at the name
    /// this workspace object remembers as the remembered draft, with no
    /// second copy and its own stage removed; a stage with another note, or
    /// of another side, finds the name taken, and the remembered draft is
    /// still reused after.
    #[test]
    fn an_equal_original_with_the_same_note_reuses_its_remembered_draft_and_any_other_collides() {
        let (_cfg, root, workspace) = workspace();
        std::fs::write(root.path().join("a.md"), "the original\n").unwrap();
        std::fs::write(root.path().join("b.md"), "the original\n").unwrap();
        std::fs::write(root.path().join("c.md"), "another side\n").unwrap();
        let mut first = stage(&workspace, "a.md", NOTE);
        let id = first.id().to_string();
        let kept = workspace.publish_recovered_original(&mut first, "original");
        assert!(
            matches!(&kept, Ok(RecoveredDraft::Proven { id: proven }) if *proven == id),
            "{kept:?}"
        );
        let draft = workspace.drafts_dir().join("original");
        let published = std::fs::metadata(draft.join("original.bin")).unwrap();

        let mut equal = stage(&workspace, "b.md", NOTE);
        let reused = workspace.publish_recovered_original(&mut equal, "original");

        assert!(
            matches!(&reused, Ok(RecoveredDraft::Proven { id: proven }) if *proven == id),
            "an equal original reuses the remembered draft: {reused:?}"
        );
        assert_eq!(entries(workspace.drafts_dir()), ["original"]);
        let now = std::fs::metadata(draft.join("original.bin")).unwrap();
        assert_eq!(
            (now.len(), now.modified().unwrap()),
            (published.len(), published.modified().unwrap())
        );
        assert_eq!(
            staging_entries(&workspace),
            Vec::<String>::new(),
            "its stage is removed"
        );

        for (rel, note) in [("a.md", "Another note."), ("c.md", NOTE)] {
            let mut other = stage(&workspace, rel, note);
            let taken = workspace.publish_recovered_original(&mut other, "original");
            assert!(
                matches!(&taken, Err(ChanError::PathAlreadyExists(name)) if name == "original"),
                "{rel} with {note:?}: {taken:?}"
            );
            assert_eq!(
                staging_entries(&workspace).len(),
                1,
                "{rel}: the stage is kept"
            );
        }
        assert_eq!(staging_entries(&workspace), Vec::<String>::new());

        let mut again = stage(&workspace, "b.md", NOTE);
        let reused = workspace.publish_recovered_original(&mut again, "original");
        assert!(
            matches!(&reused, Ok(RecoveredDraft::Proven { id: proven }) if *proven == id),
            "{reused:?}"
        );
    }

    /// Each file of a published original's draft written in place since
    /// the publication, its length kept, makes the name taken for a stage
    /// of an equal side with the same note: the marker, `draft.md` and
    /// `original.bin`.
    #[test]
    fn an_original_draft_written_in_place_since_its_publication_collides_with_an_equal_original() {
        let (_cfg, root, workspace) = workspace();
        std::fs::write(root.path().join("a.md"), "the original\n").unwrap();
        for (arm, leaf) in [
            ("marker", drafts::WORKSPACE_ID_FILE),
            ("note", "draft.md"),
            ("original", "original.bin"),
        ] {
            let name = format!("changed-{arm}");
            let mut first = stage(&workspace, "a.md", NOTE);
            let kept = workspace.publish_recovered_original(&mut first, &name);
            assert!(
                matches!(kept, Ok(RecoveredDraft::Proven { .. })),
                "{leaf}: {kept:?}"
            );
            let file = workspace.drafts_dir().join(&name).join(leaf);
            write_in_place(&file, b"~");

            let mut equal = stage(&workspace, "a.md", NOTE);
            let taken = workspace.publish_recovered_original(&mut equal, &name);

            assert!(
                matches!(&taken, Err(ChanError::PathAlreadyExists(taken)) if *taken == name),
                "{leaf} written in place: {taken:?}"
            );
            assert_eq!(std::fs::read(&file).unwrap()[0], b'~', "{leaf}");
        }
    }
}

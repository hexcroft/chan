//! Filesystem primitives for Cmd+N drafts. Each draft is a directory
//! (for example, `Drafts/untitled-1/draft.md` or a diagram's
//! `Drafts/untitled-1/untitled-1.excalidraw`) so pasted images and other
//! companions stay beside the primary file. New drafts are named
//! `untitled-N`, but the lister and `create_dir` accept any leaf name.
//!
//! This module is path-parameterized and owns no file root. `DraftStore`
//! supplies a standalone state root or a registered workspace's sidecar
//! root. A workspace's main walker, indexer and watcher read only its
//! user root; sidecar drafts enter them after promotion.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cap_std::fs::Dir;

use crate::error::{ChanError, Result};
use crate::file_identity;
use crate::fs_ops;
use crate::no_replace::{self, Placed, PrivateStage};
use crate::trash;

/// Trash original-path label prefix for a discarded draft. The trash entry
/// records a stable human-readable origin label so the user can distinguish a
/// trashed draft from a trashed workspace file. Kept as a literal so the caller
/// does not have to thread the configured directory name through.
const DRAFTS_TRASH_LABEL: &str = ".Drafts";

/// Private workspace draft lifetime marker. A standalone DraftStore does
/// not create or hide this file.
pub(crate) const WORKSPACE_ID_FILE: &str = ".chan-draft-id";

/// Handle to a single draft directory under `drafts_dir`. `name`
/// is the leaf component (e.g. `"untitled-1"`); `abs` is the
/// absolute path on disk so callers can read / write entries
/// inside without re-joining.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftRef {
    pub name: String,
    pub abs: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftInspection {
    pub name: String,
    /// Primary file leaf inside this draft directory.
    pub primary_path: String,
    pub file_count: usize,
    pub dir_count: usize,
    pub total_size: u64,
    pub has_attachments: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftPromoteMode {
    File,
    DirectoryCreated,
    DirectoryMerged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftPromoteReport {
    pub name: String,
    /// Effective file or directory target of the transfer.
    pub target_path: String,
    /// The actual primary file after promotion.
    pub primary_path: String,
    pub mode: DraftPromoteMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftIssue {
    pub name: String,
    pub message: String,
    /// Present only for a real draft directory, never a symlink or stray file.
    pub source: Option<DraftIssueSource>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftIssueSource {
    /// A damaged or missing workspace marker leaves the directory discardable without an ID.
    pub draft_id: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct DraftScan {
    inspection: DraftInspection,
    src: PathBuf,
    /// The root-level file the draft tab opens: a note's `draft.md` or
    /// a diagram's `<name>.excalidraw`. `promote_single_file` moves this
    /// leaf when the draft has no attachments.
    primary: PathBuf,
    entries: Vec<DraftEntry>,
    private_marker: bool,
    /// The lifetime ID the scan read from a workspace draft's marker.
    id: Option<String>,
    /// Where a promotion retires the source before removing it; `None`
    /// removes it in place.
    retire_into: Option<PathBuf>,
}

impl DraftScan {
    pub(crate) fn inspection(&self) -> &DraftInspection {
        &self.inspection
    }

    /// The draft's directory.
    pub(crate) fn src(&self) -> &Path {
        &self.src
    }

    /// The primary file, relative to the draft's directory.
    pub(crate) fn primary(&self) -> &Path {
        &self.primary
    }

    /// The lifetime ID in the draft's marker when it was scanned; `None`
    /// for a standalone draft, which has no marker.
    pub(crate) fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    /// The names of the draft's top-level entries, sorted.
    pub(crate) fn top_names(&self) -> Vec<OsString> {
        let mut names: Vec<OsString> = self
            .entries
            .iter()
            .filter(|entry| entry.rel.parent() == Some(Path::new("")))
            .map(|entry| entry.rel.as_os_str().to_os_string())
            .collect();
        names.sort();
        names
    }

    /// Retire the source into `staging_root` by one rename before removing
    /// it, so a reader of the drafts directory sees the draft whole until it
    /// is gone.
    pub(crate) fn retiring_into(mut self, staging_root: &Path) -> Self {
        self.retire_into = Some(staging_root.to_path_buf());
        self
    }
}

#[derive(Debug, Clone)]
struct DraftEntry {
    rel: PathBuf,
    is_dir: bool,
}

#[cfg(test)]
fn ensure_root(drafts_dir: &Path) -> Result<()> {
    fs::create_dir_all(drafts_dir).map_err(|e| {
        ChanError::io_with_context(
            e,
            format!("failed to create drafts directory {}", drafts_dir.display()),
        )
    })
}

/// Inspect every draft and return non-fatal problems.
///
/// This is intentionally a report, not a hard failure: a single
/// broken draft should warn the user on workspace boot without blocking
/// access to the rest of the workspace.
pub fn preflight(drafts_dir: &Path) -> Result<Vec<DraftIssue>> {
    preflight_inner(drafts_dir, false)
}

pub(crate) fn preflight_workspace(drafts_dir: &Path) -> Result<Vec<DraftIssue>> {
    preflight_inner(drafts_dir, true)
}

fn preflight_inner(drafts_dir: &Path, private_marker: bool) -> Result<Vec<DraftIssue>> {
    let rd = match fs::read_dir(drafts_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(ChanError::io_with_context(
                e,
                format!("failed to read drafts dir {}", drafts_dir.display()),
            ))
        }
    };
    let mut issues = Vec::new();
    for entry in rd {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                issues.push(DraftIssue {
                    name: "<unknown>".to_string(),
                    message: format!("failed to read drafts entry: {e}"),
                    source: None,
                });
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) => {
                issues.push(DraftIssue {
                    name,
                    message: format!("failed to inspect {}: {e}", path.display()),
                    source: None,
                });
                continue;
            }
        };
        if !meta.is_dir() || meta.file_type().is_symlink() {
            issues.push(DraftIssue {
                name,
                message: "draft root is not a directory".to_string(),
                source: None,
            });
            continue;
        }
        let source = Some(DraftIssueSource {
            draft_id: if private_marker {
                workspace_id(drafts_dir, &name).ok()
            } else {
                None
            },
        });
        match scan_draft_inner(drafts_dir, &name, private_marker) {
            Ok(_) => {}
            Err(ChanError::DraftBroken { message, .. }) => {
                issues.push(DraftIssue {
                    name,
                    message,
                    source,
                });
            }
            Err(e) => {
                issues.push(DraftIssue {
                    name,
                    message: e.to_string(),
                    source,
                });
            }
        }
    }
    issues.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(issues)
}

/// Create a draft directory by name. Returns the `DraftRef` for
/// the newly created entry. Errors when the name is empty,
/// contains a path separator (`/` or `\`), traverses (`..`), or
/// already exists under `drafts_dir`.
pub fn create_dir(drafts_dir: &Path, name: &str) -> Result<DraftRef> {
    validate_name(name)?;
    let abs = drafts_dir.join(name);
    if abs.exists() {
        return Err(ChanError::PathAlreadyExists(name.to_string()));
    }
    fs::create_dir_all(&abs).map_err(|e| {
        ChanError::io_with_context(
            e,
            format!("failed to create draft directory {}", abs.display()),
        )
    })?;
    Ok(DraftRef {
        name: name.to_string(),
        abs,
    })
}

/// Every name an entry has in `drafts_dir`, whatever the entry is. A name
/// for a new draft must be none of them: the draft list leaves out what is
/// not a directory, and an allocation that read the list would offer such a
/// name again and again. Empty when the drafts root doesn't exist yet.
pub(crate) fn occupied_names(drafts_dir: &Path) -> Result<HashSet<std::ffi::OsString>> {
    let failed = |e| {
        ChanError::io_with_context(
            e,
            format!("failed to read drafts dir {}", drafts_dir.display()),
        )
    };
    let rd = match fs::read_dir(drafts_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(e) => return Err(failed(e)),
    };
    rd.map(|entry| entry.map(|entry| entry.file_name()).map_err(failed))
        .collect()
}

/// Enumerate drafts under `drafts_dir`. Returns directories only
/// (a stray regular file under drafts is skipped silently so a
/// busted import doesn't take the list path down). Empty when
/// the drafts root doesn't exist yet.
pub fn list(drafts_dir: &Path) -> Result<Vec<DraftRef>> {
    let rd = match fs::read_dir(drafts_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(ChanError::io_with_context(
                e,
                format!("failed to read drafts dir {}", drafts_dir.display()),
            ))
        }
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        out.push(DraftRef {
            name: name.to_string(),
            abs: path,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Inspect a draft directory and classify whether it is still a
/// single-file draft or has directory attachments.
pub fn inspect(drafts_dir: &Path, name: &str) -> Result<DraftInspection> {
    Ok(scan_draft(drafts_dir, name)?.inspection)
}

pub(crate) fn inspect_workspace(drafts_dir: &Path, name: &str) -> Result<DraftInspection> {
    Ok(scan_workspace_draft(drafts_dir, name)?.inspection)
}

/// Move a draft into metadata trash.
pub fn discard(drafts_dir: &Path, draft_trash_dir: &Path, name: &str) -> Result<()> {
    discard_labeled(drafts_dir, draft_trash_dir, name, DRAFTS_TRASH_LABEL)
}

/// `discard` with the trash origin-label prefix chosen by the caller.
/// The label doubles as the restore destination relative to the trash's
/// owning root, so each caller names its own drafts directory: the
/// old in-tree `.Drafts` entries, or a `DraftStore`'s `Drafts`.
pub(crate) fn discard_labeled(
    drafts_dir: &Path,
    draft_trash_dir: &Path,
    name: &str,
    label_prefix: &str,
) -> Result<()> {
    validate_name(name)?;
    let src = drafts_dir.join(name);
    let meta = fs::symlink_metadata(&src).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ChanError::NotFound(format!("not found: draft `{name}` at {}", src.display()))
        } else {
            ChanError::io_with_context(e, format!("failed to inspect draft `{name}`"))
        }
    })?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(broken(name, "draft root is not a directory"));
    }
    trash::move_into(
        draft_trash_dir,
        &src,
        &format!("{label_prefix}/{name}"),
        true,
    )
}

/// A promotion target as a facade resolved it through its own capability:
/// the directory that holds the target, opened from the facade's root
/// handle, and the target's name in it. The parent must be a real directory:
/// its own name is opened without following a link, so a parent that is a
/// symbolic link, wherever it points, is refused. Everything a promotion
/// does at the target, the stage, the copy into it, the publications and the
/// syncs, goes through that handle, so an ancestor swapped for a link after
/// the facade resolved the target sends nothing through the link. Before
/// the draft is retired the parent is opened the same way once more: the
/// facade's root path must still name the root handle it opens from, and
/// the directory reached must be the one the promotion worked in. The
/// absolute path is carried for messages and for the refusal of a target
/// inside the draft, and is never opened.
pub struct PromotionTarget {
    abs: PathBuf,
    parent: Dir,
    leaf: OsString,
    reopen: Box<dyn Fn() -> std::io::Result<Dir> + Send + Sync>,
}

impl PromotionTarget {
    /// The target `rel`, a validated path relative to a facade's root, at
    /// the absolute path `abs`. `open` opens a directory relative to the
    /// root through the facade's capability, `.` naming the root itself,
    /// and first looks that the root's path still names the root handle it
    /// opens from, failing with [`no_replace::moved`] when another writer
    /// moved or replaced the root. The directory that holds the target's
    /// parent is opened with it, and the parent's own name inside that
    /// without following a link: for a path other than `.`, `open`'s answer
    /// is used only to open that name inside it, never listed or synced. A
    /// parent that is the root is opened by `open` alone. That is done now,
    /// where a moved root is a write conflict, and again for the last check.
    pub(crate) fn resolve(
        abs: PathBuf,
        rel: &Path,
        open: impl Fn(&Path) -> std::io::Result<Dir> + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::open(&abs, rel, open)?.map_err(|error| {
            let parent_abs = abs.parent().unwrap_or(&abs);
            match error.kind() {
                std::io::ErrorKind::NotFound => ChanError::NotFound(format!(
                    "not found: target parent {}",
                    parent_abs.display()
                )),
                std::io::ErrorKind::NotADirectory => ChanError::Io(format!(
                    "target parent {} is not a directory",
                    parent_abs.display()
                )),
                _ if no_replace::was_moved(&error) => ChanError::WriteConflict {
                    current_mtime_ns: None,
                },
                _ => ChanError::io_with_context(
                    error,
                    format!("failed to open target parent {}", parent_abs.display()),
                ),
            }
        })
    }

    /// [`resolve`](Self::resolve) with the failed open of the parent as the
    /// inner error, as it was answered, for a caller that reads it its own
    /// way: one that opens a parent it resolved before takes a parent gone,
    /// replaced by something else or behind a moved root as a change since
    /// then.
    pub(crate) fn open(
        abs: &Path,
        rel: &Path,
        open: impl Fn(&Path) -> std::io::Result<Dir> + Send + Sync + 'static,
    ) -> Result<std::io::Result<Self>> {
        let leaf = rel.file_name().ok_or(ChanError::PathEmpty)?.to_os_string();
        // The directory that holds the parent, and the parent's name in it;
        // no name for a parent that is the root.
        let (outer_rel, parent_name) = match rel.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                let name = parent.file_name().ok_or(ChanError::PathEmpty)?;
                let outer = match parent.parent() {
                    Some(outer) if !outer.as_os_str().is_empty() => outer.to_path_buf(),
                    _ => PathBuf::from("."),
                };
                (outer, Some(name.to_os_string()))
            }
            _ => (PathBuf::from("."), None),
        };
        let reopen = move || {
            let outer = open(&outer_rel)?;
            match &parent_name {
                Some(name) => open_real_dir(&outer, name),
                None => Ok(outer),
            }
        };
        Ok(reopen().map(|parent| Self {
            abs: abs.to_path_buf(),
            parent,
            leaf,
            reopen: Box::new(reopen),
        }))
    }

    /// The target's absolute path, for messages; never opened.
    pub(crate) fn abs(&self) -> &Path {
        &self.abs
    }

    /// The absolute path of the target's parent, for messages; never opened.
    pub(crate) fn parent_abs(&self) -> &Path {
        self.abs.parent().unwrap_or(&self.abs)
    }

    /// The target's parent, as it was opened.
    pub(crate) fn parent_dir(&self) -> &Dir {
        &self.parent
    }

    /// The target's name in its parent.
    pub(crate) fn leaf(&self) -> &OsStr {
        &self.leaf
    }

    /// Open the parent's path again, as it was opened.
    pub(crate) fn reopen(&self) -> std::io::Result<Dir> {
        (self.reopen)()
    }
}

/// Promote a draft into the workspace root with explicit no-clobber
/// semantics. The root is opened as a capability, and the target's parent
/// is resolved through it as a workspace facade resolves one, each time
/// after a look that `workspace_root` still names that capability.
pub fn promote(
    drafts_dir: &Path,
    workspace_root: &Path,
    workspace_root_canon: &Path,
    name: &str,
    target_rel: &str,
) -> Result<DraftPromoteReport> {
    let scan = scan_draft(drafts_dir, name)?;
    let target_rel_path = fs_ops::validate_rel(target_rel)?;
    let target_rel_str = fs_ops::rel_path_text(&target_rel_path);
    let target_abs =
        fs_ops::resolve_safe_strict_canon(workspace_root, workspace_root_canon, target_rel)?;
    refuse_target_inside(drafts_dir, &target_abs, &target_rel_str)?;
    let root =
        Dir::open_ambient_dir(workspace_root, cap_std::ambient_authority()).map_err(|error| {
            ChanError::io_with_context(
                error,
                format!("failed to open workspace root {}", workspace_root.display()),
            )
        })?;
    let root_path = workspace_root.to_path_buf();
    let target = PromotionTarget::resolve(target_abs, &target_rel_path, move |rel| {
        crate::rooted_fs::RootedFs::ensure_path_names_root(&root_path, &root)?;
        root.open_dir(rel)
    })?;
    promote_scanned(scan, &target, &target_rel_str)
}

/// The post-resolution half of `promote`: the editable-text gate and the
/// single-file vs directory dispatch over a target a facade resolved. The
/// library draft store calls this with the target its facade gave it, so
/// target resolution lives in exactly one place per facade instead of a
/// second copy here.
pub(crate) fn promote_scanned(
    scan: DraftScan,
    target: &PromotionTarget,
    target_rel: &str,
) -> Result<DraftPromoteReport> {
    #[cfg(test)]
    steps::reached(steps::Step::Resolved)?;
    refuse_target_inside(&scan.src, &target.abs, target_rel)?;
    if !fs_ops::is_editable_text(target_rel) && !scan.inspection.has_attachments {
        return Err(ChanError::NotEditableText(target_rel.to_string()));
    }

    let parent = TargetParent::of(target)?;
    if scan.inspection.has_attachments {
        promote_draft(scan, &parent, target_rel)
    } else {
        promote_single_file(scan, &parent, target_rel)
    }
}

pub(crate) fn refuse_target_inside(source: &Path, target: &Path, target_rel: &str) -> Result<()> {
    let source = source.canonicalize()?;
    // The leaf may be new. Resolve its deepest existing ancestor so aliases
    // of either the drafts root or the target parent cannot hide containment.
    let mut ancestor = target;
    let target = loop {
        match ancestor.canonicalize() {
            Ok(path) => break path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ancestor = ancestor.parent().ok_or(ChanError::PathEmpty)?;
            }
            Err(error) => return Err(error.into()),
        }
    };
    if target.starts_with(source) {
        return Err(ChanError::DestinationInsideSource(target_rel.to_string()));
    }
    Ok(())
}

pub(crate) fn scan_draft(drafts_dir: &Path, name: &str) -> Result<DraftScan> {
    scan_draft_inner(drafts_dir, name, false)
}

pub(crate) fn scan_workspace_draft(drafts_dir: &Path, name: &str) -> Result<DraftScan> {
    scan_draft_inner(drafts_dir, name, true)
}

fn scan_draft_inner(drafts_dir: &Path, name: &str, private_marker: bool) -> Result<DraftScan> {
    validate_name(name)?;
    let src = drafts_dir.join(name);
    let meta = fs::symlink_metadata(&src).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ChanError::NotFound(format!("not found: draft `{name}` at {}", src.display()))
        } else {
            ChanError::io_with_context(e, format!("failed to inspect draft `{name}`"))
        }
    })?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(broken(name, "draft root is not a directory"));
    }

    let id = if private_marker {
        Some(workspace_id(drafts_dir, name)?)
    } else {
        None
    };

    let mut acc = DraftScanAccum::default();
    scan_entries(name, &src, Path::new(""), &mut acc, private_marker)?;
    let primary =
        pick_primary(name, &acc).ok_or_else(|| broken(name, "draft has no primary file"))?;
    // A single root-level file with no subdirectories is a single-file
    // draft (a note's draft.md or a diagram's <name>.excalidraw);
    // anything more carries attachments and promotes as a directory.
    let has_attachments = !(acc.file_count == 1 && acc.dir_count == 0);
    Ok(DraftScan {
        inspection: DraftInspection {
            name: name.to_string(),
            primary_path: fs_ops::rel_path_text(&primary),
            file_count: acc.file_count,
            dir_count: acc.dir_count,
            total_size: acc.total_size,
            has_attachments,
        },
        src,
        primary,
        entries: acc.entries,
        private_marker,
        id,
        retire_into: None,
    })
}

/// Read the durable lifetime ID without following a substituted marker.
/// `v1:` plus 64 lowercase hex digits is a stale-writer identity, not a
/// bearer secret; the marker is neither served nor included in promotion.
pub(crate) fn workspace_id(drafts_dir: &Path, name: &str) -> Result<String> {
    validate_name(name)?;
    let dir = drafts_dir.join(name);
    let dir_meta = fs::symlink_metadata(&dir).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ChanError::NotFound(format!("not found: draft `{name}` at {}", dir.display()))
        } else {
            broken(name, format!("draft directory is unavailable: {e}"))
        }
    })?;
    if !dir_meta.is_dir() || dir_meta.file_type().is_symlink() {
        return Err(broken(name, "draft root is not a directory"));
    }
    let marker = dir.join(WORKSPACE_ID_FILE);
    let meta = fs::symlink_metadata(&marker)
        .map_err(|e| broken(name, format!("draft identity is unavailable: {e}")))?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() != 68 {
        return Err(broken(
            name,
            "draft identity marker is not a valid regular file",
        ));
    }
    let id = fs::read_to_string(&marker)
        .map_err(|e| broken(name, format!("failed to read draft identity: {e}")))?;
    parse_workspace_id(name, &id)
}

/// Whether the draft `name` is still the lifetime `id`: its marker, read
/// now as [`workspace_id`] reads it, holds that ID. A draft or a marker that
/// is gone, a marker that holds another ID and one that no longer reads as
/// an ID are all another lifetime, `StaleDraft`, and so is a link at the
/// draft's name, refused before anything below it is looked at.
pub(crate) fn ensure_lifetime(drafts_dir: &Path, name: &str, id: &str) -> Result<()> {
    match workspace_id(drafts_dir, name) {
        Ok(current) if current == id => Ok(()),
        Ok(_) | Err(ChanError::DraftBroken { .. } | ChanError::NotFound(_)) => {
            Err(crate::draft_files::stale_draft(name))
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn parse_workspace_id(name: &str, id: &str) -> Result<String> {
    let Some(hex) = id
        .strip_prefix("v1:")
        .and_then(|text| text.strip_suffix('\n'))
    else {
        return Err(broken(name, "draft identity marker has an invalid format"));
    };
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(broken(name, "draft identity marker has an invalid digest"));
    }
    Ok(id.trim_end_matches('\n').to_string())
}

/// The draft's primary file: the root-level file the tab opens. Prefers
/// `draft.md` so a note with attachments keeps its markdown as the
/// primary; otherwise `<name>.excalidraw` identifies a drawing even
/// with sibling images. The sole root-level file is the fallback.
fn pick_primary(name: &str, acc: &DraftScanAccum) -> Option<PathBuf> {
    let root_files: Vec<&PathBuf> = acc
        .entries
        .iter()
        .filter(|entry| !entry.is_dir && entry.rel.parent() == Some(Path::new("")))
        .map(|entry| &entry.rel)
        .collect();
    if root_files
        .iter()
        .any(|rel| rel.as_path() == Path::new("draft.md"))
    {
        return Some(PathBuf::from("draft.md"));
    }
    let drawing = format!("{name}.excalidraw");
    if root_files
        .iter()
        .any(|rel| rel.as_path() == Path::new(&drawing))
    {
        return Some(PathBuf::from(drawing));
    }
    match root_files.as_slice() {
        [only] => Some((*only).clone()),
        _ => None,
    }
}

/// Accumulator for the recursive draft-tree walk; the counters mirror
/// what `scan_draft` folds into `DraftInspection`.
#[derive(Default)]
struct DraftScanAccum {
    entries: Vec<DraftEntry>,
    file_count: usize,
    dir_count: usize,
    total_size: u64,
}

fn scan_entries(
    name: &str,
    root: &Path,
    rel_dir: &Path,
    acc: &mut DraftScanAccum,
    private_marker: bool,
) -> Result<()> {
    let dir = root.join(rel_dir);
    let mut read = fs::read_dir(&dir)
        .map_err(|e| broken(name, format!("failed to read {}: {e}", dir.display())))?;
    while let Some(entry) = read
        .next()
        .transpose()
        .map_err(|e| broken(name, format!("failed to read {}: {e}", dir.display())))?
    {
        let entry_name = entry.file_name();
        if private_marker
            && rel_dir.as_os_str().is_empty()
            && entry_name == OsStr::new(WORKSPACE_ID_FILE)
        {
            continue;
        }
        let rel = rel_dir.join(entry_name);
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| broken(name, format!("failed to inspect {}: {e}", path.display())))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(broken(name, format!("refusing symlink {}", rel.display())));
        }
        if ft.is_dir() {
            acc.dir_count += 1;
            acc.entries.push(DraftEntry {
                rel: rel.clone(),
                is_dir: true,
            });
            scan_entries(name, root, &rel, acc, false)?;
        } else if ft.is_file() {
            acc.file_count += 1;
            acc.total_size = acc.total_size.saturating_add(meta.len());
            acc.entries.push(DraftEntry { rel, is_dir: false });
        } else {
            return Err(broken(
                name,
                format!("refusing special file {}", rel.display()),
            ));
        }
    }
    Ok(())
}

/// The name of a promotion's staged tree inside the stage directory made for
/// it. The stage directory is the private name, claimed by an exclusive
/// `mkdir`; the tree inside it is what gets published, so whatever a failure
/// leaves behind is one directory for the stage's guard to remove.
pub(crate) const STAGED_TREE: &str = "draft";

/// A promotion target seen from its parent directory: the handle the facade
/// resolved, which every step of the promotion works under, the target's
/// name in it, and the facade's way to open the parent's path again.
struct TargetParent<'a> {
    /// The parent's absolute path, for messages only.
    abs: &'a Path,
    /// The target's absolute path, for messages only.
    target_abs: &'a Path,
    dir: &'a Dir,
    leaf: &'a OsStr,
    reopen: &'a (dyn Fn() -> std::io::Result<Dir> + Send + Sync),
}

impl<'a> TargetParent<'a> {
    fn of(target: &'a PromotionTarget) -> Result<Self> {
        Ok(Self {
            abs: target.abs.parent().ok_or(ChanError::PathEmpty)?,
            target_abs: &target.abs,
            dir: &target.parent,
            leaf: &target.leaf,
            reopen: &*target.reopen,
        })
    }
}

/// A draft copied into a private stage beside its promotion target. Its
/// stage guard holds one handle, the stage directory's own, and removes the
/// stage with it when it drops; nothing below the stage is held once staging
/// returns: where an open directory cannot be moved or removed, a handle of
/// the staged tree or of anything in it would refuse the publication of the
/// staged tree, or leave the stage behind when the guard removes it.
struct StagedDraft {
    /// Removes the stage directory, and what is still in it, when it drops.
    _stage: fs_ops::AtomicWriteStage,
    /// The staged tree, relative to the target's parent.
    tree: PathBuf,
    /// The names of the staged tree's top-level entries, sorted, so which
    /// entry a refusal names does not depend on the order the directory
    /// lists them in.
    names: Vec<OsString>,
}

/// Copy the draft into a private stage made in the target's parent. The
/// stage is made through the parent's handle and the copy is written only
/// through the handles of the directories made below it, which are all
/// closed before this returns.
fn stage_draft(scan: &DraftScan, parent: &TargetParent<'_>) -> Result<StagedDraft> {
    let (stage, tree_dir) = stage_tree(scan, parent.dir, parent.abs, &|| false)?;
    let mut names = tree_dir
        .entries()?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    names.sort();
    Ok(StagedDraft {
        tree: Path::new(stage.name()).join(STAGED_TREE),
        names,
        _stage: stage,
    })
}

/// Make a private stage in `parent`, the target's parent at `parent_abs`,
/// and copy the draft into the tree [`STAGED_TREE`] inside it, each file
/// synced, asking `cancelled` before each entry: `true` stops the copy as
/// [`ChanError::Cancelled`]. Answers the stage's guard, which removes the
/// stage when it drops, also on every failure here, and the handle of the
/// staged tree, which the caller closes before it publishes anything from
/// the stage.
pub(crate) fn stage_tree(
    scan: &DraftScan,
    parent: &Dir,
    parent_abs: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<(fs_ops::AtomicWriteStage, Dir)> {
    let staging = |error| {
        ChanError::io_with_context(
            error,
            format!("failed to stage draft in {}", parent_abs.display()),
        )
    };
    let stage = fs_ops::AtomicWriteStage::new(parent).map_err(staging)?;
    let stage_dir = open_real_dir(parent, OsStr::new(stage.name())).map_err(staging)?;
    let tree_dir = copy_dir_checked(
        &scan.src,
        &stage_dir,
        OsStr::new(STAGED_TREE),
        &scan.inspection.name,
        scan.private_marker,
        cancelled,
    )?;
    Ok((stage, tree_dir))
}

/// The workspace-relative name a refused publication found taken: `rel`
/// itself, which was being published at `published`, or the child of it
/// that a directory install names.
fn taken_rel(error: &std::io::Error, published: &Path, rel: &str) -> String {
    match no_replace::taken_child(error).and_then(|child| child.strip_prefix(published).ok()) {
        Some(below) if !below.as_os_str().is_empty() => {
            format!("{rel}/{}", fs_ops::rel_path_text(below))
        }
        _ => rel.to_string(),
    }
}

/// The answer for a publication that failed: a name another writer took is
/// the conflict naming it; a directory the publication made that another
/// writer moved or replaced while it was installed, and a file the
/// publication created and copied into that another writer replaced, wrote
/// or removed before the copy was proved, are a write conflict, since
/// another writer changed the destination while the promotion wrote it; and
/// anything else says what could not be installed. Either way nothing was
/// replaced and the draft stays.
pub(crate) fn install_error(error: std::io::Error, published: &Path, rel: &str) -> ChanError {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        return ChanError::PathAlreadyExists(taken_rel(&error, published, rel));
    }
    if no_replace::was_moved(&error) || no_replace::was_lost_after_create(&error) {
        return ChanError::WriteConflict {
            current_mtime_ns: None,
        };
    }
    ChanError::io_with_context(error, format!("failed to install draft at {rel}"))
}

/// Make what a promotion published final, then retire its draft. Each
/// receipt is settled through `base`, the handle it was published under,
/// which checks it is still where it was placed and syncs the directories it
/// placed; then `base` itself is synced. After that last sync nothing is
/// written or synced: a merge names in `target` the directory it published
/// into, which must still have the target's name in its parent; every
/// receipt is confirmed, each entry it placed looked at again as the settle
/// looked at it, since another writer can remove, replace or change one
/// while the directories are synced; and last, the target's parent is
/// opened again as [`PromotionTarget`] opened it, through the facade's
/// capability, and the directory it reaches must be the one the promotion
/// worked in, or the report would name a path that holds something else,
/// one that leaves the root, or one whose parent is a link. A failure of
/// any of these takes the publication back through `base`, exactly what was
/// placed and nothing another writer put beside or inside it, and keeps the
/// draft: a moved, replaced or changed entry is a write conflict, and a
/// failed sync is its own error. A draft is removed only once the copy that
/// replaces it is where the report says. On Unix the copy's files and the
/// directories that name them are synced before the draft is removed;
/// elsewhere the files are flushed but no directory is, so the names rest
/// on the filesystem's own journaling.
fn finish_promotion(
    scan: &DraftScan,
    target_rel: &str,
    parent: &TargetParent<'_>,
    base: &Dir,
    placed: Vec<Placed>,
    target: Option<file_identity::NodeId>,
) -> Result<()> {
    settle_placed(target_rel, parent, base, placed, target)?;
    remove_promoted_source(scan, target_rel)
}

/// [`finish_promotion`] up to the draft's retirement, for a promotion that
/// retires its draft in a later call: what `placed` holds is settled,
/// synced and confirmed through `base`, the handle it was published under
/// (`None` is the target's parent, `Some` a merge's target, the directory
/// `merged_into`), and taken back when any of it fails.
pub(crate) fn settle_published(
    target_rel: &str,
    target: &PromotionTarget,
    base: Option<&Dir>,
    placed: Vec<Placed>,
    merged_into: Option<file_identity::NodeId>,
) -> Result<()> {
    let parent = TargetParent::of(target)?;
    settle_placed(
        target_rel,
        &parent,
        base.unwrap_or(parent.dir),
        placed,
        merged_into,
    )
}

fn settle_placed(
    target_rel: &str,
    parent: &TargetParent<'_>,
    base: &Dir,
    placed: Vec<Placed>,
    target: Option<file_identity::NodeId>,
) -> Result<()> {
    let settled = (|| {
        #[cfg(test)]
        no_replace::hooks::fire(no_replace::hooks::Point::Promoted)?;
        for receipt in &placed {
            receipt.settle(base)?;
        }
        no_replace::sync_dir(base)?;
        #[cfg(test)]
        steps::reached(steps::Step::Synced)?;
        if let Some(target) = target {
            if !matches!(file_identity::dir_at(parent.dir, parent.leaf), Ok(Some(now)) if now == target)
            {
                return Err(no_replace::moved(parent.target_abs.to_path_buf()));
            }
        }
        for receipt in &placed {
            receipt.confirm(base)?;
        }
        let worked_in = file_identity::dir_node(parent.dir)?;
        let reached = (parent.reopen)().and_then(|dir| file_identity::dir_node(&dir));
        if !matches!(reached, Ok(node) if node == worked_in) {
            return Err(no_replace::moved(parent.abs.to_path_buf()));
        }
        Ok(())
    })();
    if let Err(error) = settled {
        for published in placed.into_iter().rev() {
            published.withdraw(base);
        }
        if no_replace::was_moved(&error) {
            return Err(ChanError::WriteConflict {
                current_mtime_ns: None,
            });
        }
        return Err(ChanError::io_with_context(
            error,
            format!("failed to make {target_rel} durable"),
        ));
    }
    Ok(())
}

fn promote_single_file(
    scan: DraftScan,
    parent: &TargetParent<'_>,
    target_rel: &str,
) -> Result<DraftPromoteReport> {
    // An early refusal. What keeps a target that appears after this look is
    // the publication below, which refuses a taken name.
    ensure_absent(parent, target_rel)?;
    let src_file = scan.src.join(&scan.primary);
    let placed = publish_file_copy(&src_file, parent, target_rel)?;
    finish_promotion(&scan, target_rel, parent, parent.dir, vec![placed], None)?;
    Ok(DraftPromoteReport {
        name: scan.inspection.name,
        target_path: target_rel.to_string(),
        primary_path: target_rel.to_string(),
        mode: DraftPromoteMode::File,
    })
}

/// Copy the draft file `src` into a temporary this call creates beside the
/// target, and publish it under the target's name without replacing
/// anything there.
fn publish_file_copy(src: &Path, parent: &TargetParent<'_>, target_rel: &str) -> Result<Placed> {
    stage_file_copy(src, parent.dir, parent.target_abs)?
        .publish_new_tracked(parent.leaf)
        .map_err(|error| install_error(error, Path::new(parent.leaf), target_rel))
}

/// Copy the draft file `src` into a temporary this call creates in
/// `parent`, the parent of the target at `target_abs`, with the draft
/// file's permission bits, and sync it. The temporary is removed when it
/// drops unpublished, also on every failure here.
pub(crate) fn stage_file_copy<P: std::ops::Deref<Target = Dir>>(
    src: &Path,
    parent: P,
    target_abs: &Path,
) -> Result<fs_ops::AtomicWriteTemp<P>> {
    let copy_error = |error: std::io::Error| {
        ChanError::io_with_context(
            error,
            format!(
                "failed to copy draft file {} to {}",
                src.display(),
                target_abs.display()
            ),
        )
    };
    let mut source = fs::File::open(src).map_err(copy_error)?;
    let mut tmp = fs_ops::AtomicWriteTemp::new(parent, fs_ops::AtomicWriteDestination::Create)
        .map_err(copy_error)?;
    std::io::copy(&mut source, tmp.as_file_mut()).map_err(copy_error)?;
    // The draft file's permission bits, which a plain copy would carry.
    let permissions = source.metadata().map_err(copy_error)?.permissions();
    tmp.as_file()
        .set_permissions(cap_std::fs::Permissions::from_std(permissions))
        .map_err(copy_error)?;
    tmp.as_file().sync_all().map_err(copy_error)?;
    Ok(tmp)
}

fn promote_draft(
    scan: DraftScan,
    parent: &TargetParent<'_>,
    target_rel: &str,
) -> Result<DraftPromoteReport> {
    // An early look. What keeps a target that appears after it is the
    // publication, which refuses a taken name.
    match parent.dir.symlink_metadata(parent.leaf) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            copy_draft_into_existing_dir(scan, parent, target_rel)
        }
        Ok(_) => Err(ChanError::PathAlreadyExists(target_rel.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            copy_draft_to_new_dir(scan, parent, target_rel)
        }
        Err(e) => Err(ChanError::io_with_context(
            e,
            format!("failed to inspect target {target_rel}"),
        )),
    }
}

pub(crate) fn preflight_draft_merge(
    scan: &DraftScan,
    target: &Dir,
    target_rel: &str,
) -> Result<()> {
    for entry in &scan.entries {
        if target.symlink_metadata(&entry.rel).is_ok() {
            let rel = format!("{target_rel}/{}", fs_ops::rel_path_text(&entry.rel));
            return Err(ChanError::PathAlreadyExists(rel));
        }
    }
    Ok(())
}

fn copy_draft_to_new_dir(
    scan: DraftScan,
    parent: &TargetParent<'_>,
    target_rel: &str,
) -> Result<DraftPromoteReport> {
    let stage = stage_draft(&scan, parent)?;
    let to = Path::new(parent.leaf);
    let placed = no_replace::publish_tracked(parent.dir, PrivateStage::claimed(&stage.tree), to)
        .map_err(|error| install_error(error, to, target_rel))?;
    finish_promotion(&scan, target_rel, parent, parent.dir, vec![placed], None)?;
    let primary_path = format!("{target_rel}/{}", fs_ops::rel_path_text(&scan.primary));
    Ok(DraftPromoteReport {
        name: scan.inspection.name,
        target_path: target_rel.to_string(),
        primary_path,
        mode: DraftPromoteMode::DirectoryCreated,
    })
}

/// Publish each top-level entry of the staged draft into the existing
/// target, in name order, none of them over an entry that has its name. The
/// target is opened once, without following a link, and every entry is
/// published through that handle, so a target another writer moves away
/// and replaces meanwhile never receives one. A failure takes back the
/// entries already published, each by what was placed and never as a
/// subtree, so a file another writer put inside a directory this promotion
/// placed stays where it is.
fn copy_draft_into_existing_dir(
    scan: DraftScan,
    parent: &TargetParent<'_>,
    target_rel: &str,
) -> Result<DraftPromoteReport> {
    let moved = || ChanError::WriteConflict {
        current_mtime_ns: None,
    };
    let target_node = file_identity::dir_at(parent.dir, parent.leaf)
        .map_err(|error| {
            ChanError::io_with_context(error, format!("failed to inspect target {target_rel}"))
        })?
        .ok_or_else(moved)?;
    let target = file_identity::open_dir_at(parent.dir, parent.leaf, target_node)
        .map_err(|error| {
            ChanError::io_with_context(error, format!("failed to open target {target_rel}"))
        })?
        .ok_or_else(moved)?;
    preflight_draft_merge(&scan, &target, target_rel)?;
    let stage = stage_draft(&scan, parent)?;
    let mut placed = Vec::new();
    let published = stage.names.iter().try_for_each(|name| {
        let child_rel = format!("{target_rel}/{}", name.to_string_lossy());
        // An early refusal; the publication is what refuses a late entry.
        if target.symlink_metadata(name).is_ok() {
            return Err(ChanError::PathAlreadyExists(child_rel));
        }
        let to = Path::new(name);
        let child = no_replace::publish_tracked_into(
            parent.dir,
            PrivateStage::claimed(&stage.tree.join(name)),
            &target,
            to,
        )
        .map_err(|error| install_error(error, to, &child_rel))?;
        placed.push(child);
        Ok(())
    });
    if let Err(error) = published {
        for child in placed.into_iter().rev() {
            child.withdraw(&target);
        }
        return Err(error);
    }
    finish_promotion(
        &scan,
        target_rel,
        parent,
        &target,
        placed,
        Some(target_node),
    )?;
    let primary_path = format!("{target_rel}/{}", fs_ops::rel_path_text(&scan.primary));
    Ok(DraftPromoteReport {
        name: scan.inspection.name,
        target_path: target_rel.to_string(),
        primary_path,
        mode: DraftPromoteMode::DirectoryMerged,
    })
}

/// One entry of a draft tree as one look saw it: a file with the marks a
/// write, a replacement or a rename moves, or a directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryIdentity {
    File(file_identity::FileId),
    Dir(file_identity::NodeId),
}

impl EntryIdentity {
    /// Whether `other` is an entry of the same kind and, for a file, the
    /// same length: what a copy of this entry is.
    pub(crate) fn same_shape(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::File(file), Self::File(other)) => file.len() == other.len(),
            (Self::Dir(_), Self::Dir(_)) => true,
            _ => false,
        }
    }
}

/// What [`tree_identities`] reads of a tree.
pub(crate) type TreeIdentities = Vec<(PathBuf, EntryIdentity)>;

/// Every entry below `dir`, by its path relative to `dir`, each with the
/// identity one look read: the names of each directory in sorted order, a
/// directory before what it holds. Each directory is opened from its
/// parent's handle without following a link and must be the directory the
/// look saw. `skip_marker` leaves out a top-level lifetime marker. An entry
/// that is neither a regular file nor a directory is
/// `ErrorKind::InvalidInput`. Two walks of a tree are equal only while no
/// entry was added, removed, replaced, renamed or written in between.
pub(crate) fn tree_identities(dir: &Dir, skip_marker: bool) -> std::io::Result<TreeIdentities> {
    let mut out = Vec::new();
    walk_identities(dir, Path::new(""), skip_marker, &mut out)?;
    Ok(out)
}

fn walk_identities(
    dir: &Dir,
    rel_dir: &Path,
    skip_marker: bool,
    out: &mut TreeIdentities,
) -> std::io::Result<()> {
    let mut names = dir
        .entries()?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    names.sort();
    for name in names {
        if skip_marker && name == OsStr::new(WORKSPACE_ID_FILE) {
            continue;
        }
        let rel = rel_dir.join(&name);
        if let Some(file) = file_identity::file_at(dir, &name)? {
            out.push((rel, EntryIdentity::File(file)));
        } else if let Some(node) = file_identity::dir_at(dir, &name)? {
            let below = file_identity::open_dir_at(dir, &name, node)?.ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!(
                        "directory was replaced while it was read: {}",
                        rel.display()
                    ),
                )
            })?;
            out.push((rel.clone(), EntryIdentity::Dir(node)));
            walk_identities(&below, &rel, false, out)?;
        } else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("neither a file nor a directory: {}", rel.display()),
            ));
        }
    }
    Ok(())
}

/// The identity of every entry of the scanned draft, read now
/// ([`tree_identities`]), the draft's own directory opened without following
/// a link. A draft that no longer holds exactly the entries the scan listed,
/// or that is gone, changed since the scan: `WriteConflict`.
pub(crate) fn draft_identities(scan: &DraftScan) -> Result<TreeIdentities> {
    let changed = || ChanError::WriteConflict {
        current_mtime_ns: None,
    };
    let name = &scan.inspection.name;
    let read = (|| {
        let drafts_dir = scan.src.parent().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "draft has no parent")
        })?;
        let drafts = Dir::open_ambient_dir(drafts_dir, cap_std::ambient_authority())?;
        let draft = open_real_dir(&drafts, OsStr::new(name))?;
        tree_identities(&draft, scan.private_marker)
    })();
    let identities = match read {
        Ok(identities) => identities,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::NotADirectory
                    | std::io::ErrorKind::InvalidInput
            ) =>
        {
            return Err(changed())
        }
        Err(error) => {
            return Err(ChanError::io_with_context(
                error,
                format!("failed to read draft `{name}`"),
            ))
        }
    };
    let mut scanned: Vec<(&Path, bool)> = scan
        .entries
        .iter()
        .map(|entry| (entry.rel.as_path(), entry.is_dir))
        .collect();
    let mut read: Vec<(&Path, bool)> = identities
        .iter()
        .map(|(rel, identity)| (rel.as_path(), matches!(identity, EntryIdentity::Dir(_))))
        .collect();
    scanned.sort();
    read.sort();
    if scanned != read {
        return Err(changed());
    }
    Ok(identities)
}

/// Open the directory `leaf` in `parent` without following a link, and only
/// while it is a directory. A link or anything else at the name is
/// `ErrorKind::NotADirectory`; an absent name is `ErrorKind::NotFound`.
fn open_real_dir(parent: &Dir, leaf: &OsStr) -> std::io::Result<Dir> {
    open_real_dir_with(parent, leaf, file_identity::open_dir_at)
}

/// [`open_real_dir`] with `open` as the open of the directory's handle:
/// [`file_identity::open_dir_at`] for a handle to work in,
/// [`file_identity::pass_dir_at`] for one only passed through.
fn open_real_dir_with(
    parent: &Dir,
    leaf: &OsStr,
    open: fn(&Dir, &OsStr, file_identity::NodeId) -> std::io::Result<Option<Dir>>,
) -> std::io::Result<Dir> {
    let not_a_directory = || {
        std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            format!("not a directory: {}", Path::new(leaf).display()),
        )
    };
    let node = file_identity::dir_at(parent, leaf)?.ok_or_else(not_a_directory)?;
    open(parent, leaf, node)?.ok_or_else(not_a_directory)
}

/// Open the directory `rel` below `root` as the base to open a name inside
/// it from, one name at a time, each as [`open_real_dir`] does but with
/// [`file_identity::pass_dir_at`]: a link at any component is refused
/// wherever it points, and a directory this process may search but not
/// list is passed through. `.` is `root` itself. For any other path the
/// answer is good only for opening and looking at names inside it, and
/// must not be listed or synced: on Linux, Android and FreeBSD it is an
/// `O_PATH` handle, of a directory that may grant no read. `rel` is relative and
/// holds only names and `.`; anything else is `ErrorKind::InvalidInput`.
pub(crate) fn open_lookup_base(root: &Dir, rel: &Path) -> std::io::Result<Dir> {
    let mut dir = root.try_clone()?;
    for component in rel.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(name) => {
                dir = open_real_dir_with(&dir, name, file_identity::pass_dir_at)?
            }
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("not a path of names: {}", rel.display()),
                ))
            }
        }
    }
    Ok(dir)
}

/// Make the directory `leaf` in `parent` and copy the draft directory `src`
/// into it, refusing a symlink or a special file in the draft. What is
/// written goes through `parent` and the handles of the directories made
/// below it, each opened without following a link; no path to the stage is
/// ever opened. `cancelled` is asked before each entry copied, and `true` stops
/// the copy as [`ChanError::Cancelled`] with what was copied left for the
/// stage's owner to remove. Answers the handle of the directory made.
fn copy_dir_checked(
    src: &Path,
    parent: &Dir,
    leaf: &OsStr,
    name: &str,
    private_marker: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Dir> {
    parent.create_dir(leaf)?;
    let dst = open_real_dir(parent, leaf)?;
    for entry in fs::read_dir(src)
        .map_err(|e| broken(name, format!("failed to read {}: {e}", src.display())))?
    {
        let entry =
            entry.map_err(|e| broken(name, format!("failed to read {}: {e}", src.display())))?;
        let src_path = entry.path();
        let entry_name = entry.file_name();
        if private_marker && entry_name == OsStr::new(WORKSPACE_ID_FILE) {
            continue;
        }
        // Asked once per entry that is copied, whatever order the directory
        // lists the marker in.
        if cancelled() {
            return Err(ChanError::Cancelled);
        }
        let meta = fs::symlink_metadata(&src_path).map_err(|e| {
            broken(
                name,
                format!("failed to inspect {}: {e}", src_path.display()),
            )
        })?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(broken(
                name,
                format!("refusing symlink {}", src_path.display()),
            ));
        }
        if ft.is_dir() {
            copy_dir_checked(&src_path, &dst, &entry_name, name, false, cancelled)?;
        } else if ft.is_file() {
            copy_file_into(&src_path, &dst, &entry_name).map_err(|e| {
                ChanError::io_with_context(
                    e,
                    format!(
                        "failed to copy draft file {} into its stage",
                        src_path.display()
                    ),
                )
            })?;
        } else {
            return Err(broken(
                name,
                format!("refusing special file {}", src_path.display()),
            ));
        }
    }
    Ok(dst)
}

/// Copy the draft file `src` to a new file `leaf` in `dir`, with the draft
/// file's permission bits, and sync it.
fn copy_file_into(src: &Path, dir: &Dir, leaf: &OsStr) -> std::io::Result<()> {
    let mut source = fs::File::open(src)?;
    let mut options = cap_std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    let mut target = dir.open_with(leaf, &options)?.into_std();
    std::io::copy(&mut source, &mut target)?;
    target.set_permissions(source.metadata()?.permissions())?;
    target.sync_all()
}

/// Remove a promoted draft's source once its target is written.
///
/// A workspace draft is first retired into staging by one rename, so a
/// reader of the drafts directory lists it whole until it is gone. If that
/// rename fails the draft stays whole where it was and the promotion reports
/// it unfinished. Once it has moved, the target holds the draft and the
/// drafts directory does not, so the promotion has happened: a retired
/// copy that cannot be removed is left, with a warning, for the sweep of a
/// later open. A standalone draft is removed in place; its reader lists a
/// directory, never a broken draft.
pub(crate) fn remove_promoted_source(scan: &DraftScan, target_rel: &str) -> Result<()> {
    let Some(staging_root) = &scan.retire_into else {
        return source_removing(&scan.src, &scan.src)
            .and_then(|()| fs::remove_dir_all(&scan.src))
            .map_err(|error| unfinished(scan, target_rel, error));
    };
    let retired = retire_to_staging(scan, staging_root, target_rel)?;
    remove_retired(scan, &retired);
    Ok(())
}

/// Rename the scanned draft into a fresh entry of `staging_root` and answer
/// the entry's path. A rename that fails leaves the draft whole where it was
/// and is `DraftBroken`, the target at `target_rel` published.
pub(crate) fn retire_to_staging(
    scan: &DraftScan,
    staging_root: &Path,
    target_rel: &str,
) -> Result<PathBuf> {
    let failed = |error| unfinished(scan, target_rel, error);
    let retired = staging_entry(staging_root, &scan.inspection.name).map_err(failed)?;
    fs::rename(&scan.src, &retired).map_err(failed)?;
    Ok(retired)
}

/// Remove `retired`, the scanned draft's copy in staging. A copy that cannot
/// be removed is left, with a warning, for the sweep of a later open.
pub(crate) fn remove_retired(scan: &DraftScan, retired: &Path) {
    if let Err(error) =
        source_removing(&scan.src, retired).and_then(|()| fs::remove_dir_all(retired))
    {
        tracing::warn!(
            retired = %retired.display(),
            %error,
            "a promoted draft's retired copy stays until a later open sweeps it"
        );
    }
}

fn unfinished(scan: &DraftScan, target_rel: &str, error: std::io::Error) -> ChanError {
    broken(
        &scan.inspection.name,
        format!("saved to {target_rel} but failed to remove draft: {error}"),
    )
}

/// Whether `retired`, the scanned draft's copy in staging, holds exactly the
/// entries of `planned`, each the entry it was: [`tree_identities`] of the
/// copy, its directory opened from the staging directory without following a
/// link, equals `planned`, read from the draft with the same marker left
/// out. The rename into staging keeps every entry below the draft's
/// directory as it was, so only an entry written, replaced, added or
/// removed since `planned` was read tells the two apart. A copy that cannot
/// be read whole, one that holds an entry neither a file nor a directory
/// among them, is not.
pub(crate) fn retired_unchanged(
    scan: &DraftScan,
    retired: &Path,
    planned: &TreeIdentities,
) -> bool {
    let read = || -> std::io::Result<TreeIdentities> {
        #[cfg(test)]
        steps::reached(steps::Step::Retired)?;
        let (Some(staging), Some(leaf)) = (retired.parent(), retired.file_name()) else {
            return Err(std::io::ErrorKind::NotFound.into());
        };
        let staging = Dir::open_ambient_dir(staging, cap_std::ambient_authority())?;
        let copy = open_real_dir(&staging, leaf)?;
        tree_identities(&copy, scan.private_marker)
    };
    read().is_ok_and(|identities| identities == *planned)
}

/// The test seam's `SOURCE_REMOVING` step: `dir` is about to be removed for
/// the draft at `src`.
#[cfg(any(test, feature = "test-hooks"))]
fn source_removing(src: &Path, dir: &Path) -> std::io::Result<()> {
    let drafts_dir = src.parent().unwrap_or(src);
    crate::draft_hold::reached(drafts_dir, crate::draft_hold::SOURCE_REMOVING, dir)
}

#[cfg(not(any(test, feature = "test-hooks")))]
fn source_removing(_src: &Path, _dir: &Path) -> std::io::Result<()> {
    Ok(())
}

static NEXT_STAGING_ENTRY: AtomicU64 = AtomicU64::new(0);

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// A fresh path under `staging_root` for the draft `name`, named
/// `<name>.<unix secs>.<pid>.<seq>`: the stamp gives a later open's sweep the
/// entry's age, and the process ID and sequence keep two entries of one name
/// apart. Creates `staging_root` when it is missing and refuses one that is
/// not a real directory, since an alias there would carry a draft's files
/// outside the store. The entry itself is not created.
pub(crate) fn staging_entry(staging_root: &Path, name: &str) -> std::io::Result<PathBuf> {
    match fs::create_dir(staging_root) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let meta = fs::symlink_metadata(staging_root)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(std::io::Error::other(format!(
            "drafts staging {} is not a directory",
            staging_root.display()
        )));
    }
    let sequence = NEXT_STAGING_ENTRY.fetch_add(1, Ordering::Relaxed);
    Ok(staging_root.join(format!(
        "{name}.{}.{}.{sequence}",
        unix_secs(),
        std::process::id()
    )))
}

/// Remove the staging entries stamped more than `max_age` ago. Best effort,
/// as the trash sweep is: an entry that cannot be read or removed waits for a
/// later open, and a name this module did not make is left alone.
pub(crate) fn sweep_staging(staging_root: &Path, max_age: Duration) {
    let Ok(read) = fs::read_dir(staging_root) else {
        return;
    };
    let now = unix_secs();
    for entry in read.flatten() {
        let file_name = entry.file_name();
        let Some(stamp) = file_name.to_str().and_then(staging_stamp) else {
            continue;
        };
        if now.saturating_sub(stamp) <= max_age.as_secs() {
            continue;
        }
        let path = entry.path();
        if fs::symlink_metadata(&path)
            .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
        {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// The unix seconds in a staging entry's name, or `None` for a name
/// [`staging_entry`] did not make.
fn staging_stamp(file_name: &str) -> Option<u64> {
    let mut parts = file_name.rsplitn(4, '.');
    parts.next()?.parse::<u64>().ok()?;
    parts.next()?.parse::<u32>().ok()?;
    let secs = parts.next()?.parse().ok()?;
    parts.next().filter(|name| !name.is_empty())?;
    Some(secs)
}

/// Refuse a target name its parent already holds, whatever holds it.
fn ensure_absent(parent: &TargetParent<'_>, rel: &str) -> Result<()> {
    if parent.dir.symlink_metadata(parent.leaf).is_ok() {
        return Err(ChanError::PathAlreadyExists(rel.to_string()));
    }
    Ok(())
}

fn broken(name: &str, message: impl Into<String>) -> ChanError {
    ChanError::DraftBroken {
        name: name.to_string(),
        message: message.into(),
    }
}

pub(crate) fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(ChanError::Io("draft name cannot be empty".into()));
    }
    if name.contains('/') || name.contains('\\') {
        return Err(ChanError::Io(format!(
            "draft name `{name}` must not contain path separators"
        )));
    }
    if name == "." || name == ".." {
        return Err(ChanError::Io(format!("draft name `{name}` is reserved")));
    }
    Ok(())
}

/// Test-only points inside a promotion, per thread, where a test acts as
/// another writer. A hook runs once, the next time this thread reaches its
/// step, and an error it answers fails the promotion there.
#[cfg(test)]
pub(crate) mod steps {
    use std::cell::RefCell;
    use std::io;

    /// A point inside a promotion.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Step {
        /// A standalone facade looked at each existing component of the
        /// target and has not opened the target's parent yet.
        Checked,
        /// The promotion holds the target its facade resolved and has
        /// staged nothing.
        Resolved,
        /// A workspace draft's retirement renamed it into staging and has
        /// not read its copy there. An error is a read of the copy that
        /// failed.
        Retired,
        /// Every directory the promotion makes durable is synced, and what
        /// it placed has not been looked at a last time.
        Synced,
    }

    type Hook = Box<dyn FnOnce() -> io::Result<()>>;

    thread_local! {
        static HOOKS: RefCell<Vec<(Step, Hook)>> = const { RefCell::new(Vec::new()) };
    }

    /// Run `hook` once, the next time this thread reaches `step`. Hooks set
    /// for one step run in the order they were set, one per visit.
    pub(crate) fn at(step: Step, hook: impl FnOnce() -> io::Result<()> + 'static) {
        HOOKS.with(|hooks| hooks.borrow_mut().push((step, Box::new(hook))));
    }

    pub(crate) fn reached(step: Step) -> io::Result<()> {
        let hook = HOOKS.with(|hooks| {
            let mut hooks = hooks.borrow_mut();
            let index = hooks.iter().position(|(at, _)| *at == step)?;
            Some(hooks.remove(index).1)
        });
        hook.map_or(Ok(()), |hook| hook())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::no_replace::hooks::{self, Arm, Point};
    use std::cell::Cell;
    use std::rc::Rc;
    use tempfile::TempDir;

    /// Every entry under `root` at any depth, by its root-relative name with
    /// `/` separators, as the directory lists it.
    fn entries(root: &Path) -> Vec<(String, PathBuf, fs::FileType)> {
        let mut out = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(folder) = pending.pop() {
            for entry in fs::read_dir(&folder).unwrap() {
                let entry = entry.unwrap();
                let (path, kind) = (entry.path(), entry.file_type().unwrap());
                if kind.is_dir() {
                    pending.push(path.clone());
                }
                let rel = fs_ops::rel_path_text(path.strip_prefix(root).unwrap());
                out.push((rel, path, kind));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// The tree under `root` as names and what each holds: a file's text, or
    /// `/` for a directory.
    fn snapshot(root: &Path) -> Vec<(String, String)> {
        entries(root)
            .into_iter()
            .map(|(rel, path, kind)| {
                let held = if kind.is_dir() {
                    "/".to_string()
                } else {
                    fs::read_to_string(&path).unwrap_or_else(|error| panic!("{rel}: {error}"))
                };
                (rel, held)
            })
            .collect()
    }

    /// A tree written out by hand in `snapshot`'s form. The directories a
    /// name sits in are implied.
    fn tree(items: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut tree = std::collections::BTreeMap::new();
        for (rel, held) in items {
            let mut folder = Path::new(rel).parent();
            while let Some(dir) = folder.filter(|dir| !dir.as_os_str().is_empty()) {
                tree.insert(fs_ops::rel_path_text(dir), "/".to_string());
                folder = dir.parent();
            }
            tree.insert(rel.to_string(), held.to_string());
        }
        tree.into_iter().collect()
    }

    /// A drafts directory and a workspace root with an empty `notes/`, side
    /// by side under one temporary root, and the draft `untitled-1`.
    struct Fixture {
        tmp: TempDir,
        drafts: PathBuf,
        workspace: PathBuf,
        draft: DraftRef,
    }

    impl Fixture {
        fn new(files: &[(&str, &str)]) -> Self {
            let tmp = TempDir::new().unwrap();
            let drafts = tmp.path().join("drafts");
            let workspace = tmp.path().join("workspace");
            ensure_root(&drafts).unwrap();
            fs::create_dir_all(workspace.join("notes")).unwrap();
            let draft = create_dir(&drafts, "untitled-1").unwrap();
            for (rel, text) in files {
                let path = draft.abs.join(rel);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text).unwrap();
            }
            Self {
                tmp,
                drafts,
                workspace,
                draft,
            }
        }

        fn at(&self, rel: &str) -> PathBuf {
            self.workspace.join(rel)
        }

        fn promote(&self, target: &str) -> Result<DraftPromoteReport> {
            promote(
                &self.drafts,
                &self.workspace,
                &self.workspace.canonicalize().unwrap(),
                "untitled-1",
                target,
            )
        }

        /// A promotion that failed retires nothing: the draft still holds
        /// every file with its bytes.
        fn assert_draft_kept(&self, files: &[(&str, &str)], case: &str) {
            assert!(self.draft.abs.is_dir(), "{case}: the draft was retired");
            assert_eq!(snapshot(&self.draft.abs), tree(files), "{case}: draft");
        }

        /// No entry anywhere under the temporary root, the target's parent
        /// included, has a staging name: a promotion that finished, or
        /// failed, leaves none behind.
        fn assert_nothing_staged(&self, case: &str) {
            let left: Vec<String> = entries(self.tmp.path())
                .into_iter()
                .map(|(rel, ..)| rel)
                .filter(|rel| {
                    let leaf = rel.rsplit('/').next().unwrap_or(rel);
                    leaf.starts_with(".chan-write-") || leaf.contains(".chan-draft-tmp-")
                })
                .collect();
            assert!(left.is_empty(), "{case}: staged names left: {left:?}");
        }
    }

    fn assert_taken(error: &ChanError, rel: &str, case: &str) {
        assert!(
            matches!(error, ChanError::PathAlreadyExists(taken) if taken == rel),
            "{case}: want PathAlreadyExists({rel}), got {error:?}"
        );
    }

    /// Set `hook` at `point` and answer a flag it raises when it runs: an
    /// interference that never happened proves nothing.
    fn at(point: Point, hook: impl FnOnce() -> std::io::Result<()> + 'static) -> Rc<Cell<bool>> {
        let fired = Rc::new(Cell::new(false));
        let flag = Rc::clone(&fired);
        hooks::at(point, move || {
            flag.set(true);
            hook()
        });
        fired
    }

    const NOTE: [(&str, &str); 1] = [("draft.md", "mine")];
    const NOTE_WITH_IMAGE: [(&str, &str); 2] = [("draft.md", "mine"), ("image.png", "png")];

    /// A file another writer puts at a single-file promotion's target after
    /// the promotion's own look, right before the publication.
    fn single_file_target_taken_late(arm: Arm) {
        let case = format!("{arm:?}");
        let _arm = hooks::force(arm);
        let fx = Fixture::new(&NOTE);
        let landed = at(Point::Publish, {
            let target = fx.at("notes/note.md");
            move || fs::write(target, "theirs")
        });

        let error = fx.promote("notes/note.md").unwrap_err();

        assert!(landed.get(), "{case}: the other writer never acted");
        assert_taken(&error, "notes/note.md", &case);
        assert_eq!(
            snapshot(&fx.at("notes")),
            tree(&[("note.md", "theirs")]),
            "{case}"
        );
        fx.assert_draft_kept(&NOTE, &case);
        fx.assert_nothing_staged(&case);
    }

    #[test]
    fn a_single_file_promotion_keeps_a_file_put_at_its_target_after_its_look_and_keeps_the_draft() {
        single_file_target_taken_late(Arm::Native);
    }

    /// What another writer puts at a new-directory promotion's target.
    #[derive(Clone, Copy, Debug)]
    enum Foreign {
        EmptyDirectory,
        File,
    }

    fn new_directory_target_taken_late(arm: Arm, foreign: Foreign) {
        let case = format!("{arm:?}, {foreign:?}");
        let _arm = hooks::force(arm);
        let fx = Fixture::new(&NOTE_WITH_IMAGE);
        let landed = at(Point::Publish, {
            let target = fx.at("notes/bundle");
            move || match foreign {
                Foreign::EmptyDirectory => fs::create_dir(target),
                Foreign::File => fs::write(target, "theirs"),
            }
        });

        let error = fx.promote("notes/bundle").unwrap_err();

        assert!(landed.get(), "{case}: the other writer never acted");
        assert_taken(&error, "notes/bundle", &case);
        let kept = match foreign {
            Foreign::EmptyDirectory => tree(&[("bundle", "/")]),
            Foreign::File => tree(&[("bundle", "theirs")]),
        };
        assert_eq!(snapshot(&fx.at("notes")), kept, "{case}");
        fx.assert_draft_kept(&NOTE_WITH_IMAGE, &case);
        fx.assert_nothing_staged(&case);
    }

    #[test]
    fn a_new_directory_promotion_keeps_an_empty_directory_put_at_its_target_after_its_look() {
        new_directory_target_taken_late(Arm::Native, Foreign::EmptyDirectory);
    }

    #[test]
    fn a_new_directory_promotion_keeps_a_file_put_at_its_target_after_its_look() {
        new_directory_target_taken_late(Arm::Native, Foreign::File);
    }

    /// A merge into `notes/` whose second entry in name order, `image.png`,
    /// is taken by another writer right before its publication; then the
    /// same promotion again once that writer's file is gone.
    fn merge_second_entry_taken_late(arm: Arm) {
        let case = format!("{arm:?}");
        let _arm = hooks::force(arm);
        let fx = Fixture::new(&NOTE_WITH_IMAGE);
        fs::write(fx.at("notes/keep.txt"), "kept").unwrap();
        let first = at(Point::Publish, || Ok(()));
        let second = at(Point::Publish, {
            let taken = fx.at("notes/image.png");
            move || fs::write(taken, "theirs")
        });

        let error = fx.promote("notes").unwrap_err();

        assert!(
            first.get() && second.get(),
            "{case}: the other writer never acted"
        );
        assert_taken(&error, "notes/image.png", &case);
        assert_eq!(
            snapshot(&fx.at("notes")),
            tree(&[("image.png", "theirs"), ("keep.txt", "kept")]),
            "{case}: the first entry is withdrawn and nothing else is touched"
        );
        fx.assert_draft_kept(&NOTE_WITH_IMAGE, &case);
        fx.assert_nothing_staged(&case);

        fs::remove_file(fx.at("notes/image.png")).unwrap();
        let report = fx.promote("notes").unwrap();

        assert_eq!(report.mode, DraftPromoteMode::DirectoryMerged, "{case}");
        assert_eq!(report.primary_path, "notes/draft.md", "{case}");
        assert_eq!(
            snapshot(&fx.at("notes")),
            tree(&[
                ("draft.md", "mine"),
                ("image.png", "png"),
                ("keep.txt", "kept")
            ]),
            "{case}"
        );
        assert!(!fx.draft.abs.exists(), "{case}: the draft is retired");
        fx.assert_nothing_staged(&case);
    }

    #[test]
    fn a_merge_whose_second_entry_is_taken_withdraws_the_first_keeps_the_draft_and_can_retry() {
        merge_second_entry_taken_late(Arm::Native);
    }

    #[test]
    fn a_merge_publishes_its_entries_in_name_order_whatever_order_they_were_written_in() {
        let _arm = hooks::force(Arm::Native);
        // Written out of name order, so a listing in creation order, in
        // reverse creation order or in hash order is not the sorted one.
        let files = [
            ("m.png", "m"),
            ("a.png", "a"),
            ("draft.md", "mine"),
            ("z.png", "z"),
        ];
        let fx = Fixture::new(&files);
        let placed_before = Rc::new(std::cell::RefCell::new(Vec::new()));
        let fired: Vec<_> = files
            .iter()
            .map(|_| {
                at(Point::Publish, {
                    let (placed_before, notes) = (Rc::clone(&placed_before), fx.at("notes"));
                    move || {
                        let mut names = fs::read_dir(&notes)?
                            .map(|entry| {
                                entry.map(|entry| entry.file_name().to_string_lossy().into_owned())
                            })
                            .collect::<std::io::Result<Vec<_>>>()?;
                        names.sort();
                        placed_before.borrow_mut().push(names.join(" "));
                        Ok(())
                    }
                })
            })
            .collect();

        fx.promote("notes").unwrap();

        assert!(fired.iter().all(|fired| fired.get()));
        assert_eq!(
            *placed_before.borrow(),
            ["", "a.png", "a.png draft.md", "a.png draft.md m.png"]
        );
    }

    /// What another writer does inside the directory a failing merge placed
    /// first.
    #[derive(Clone, Copy, Debug)]
    enum Interference {
        Nothing,
        AddsAFile,
        AppendsToAPlacedFile,
        ReplacesAPlacedFile,
    }

    /// A draft whose first entry in name order is a directory of three
    /// files, so a merge places `assets/` before `draft.md`.
    const NOTE_WITH_ASSETS: [(&str, &str); 4] = [
        ("assets/a.png", "alpha"),
        ("assets/b.png", "bravo"),
        ("assets/c.png", "charlie"),
        ("draft.md", "mine"),
    ];

    /// Merge into `notes/` with `draft.md` taken by another writer at its
    /// publication, after `assets/` was placed, while the same writer acts
    /// inside `assets/` as `interference` says. The rollback must leave
    /// `notes/` holding what it held, the other writer's `draft.md`, and
    /// exactly `survivors` from `assets/`.
    fn merge_rollback_inside_a_placed_directory(
        arm: Arm,
        interference: Interference,
        survivors: &[(&str, &str)],
    ) {
        let case = format!("{arm:?}, {interference:?}");
        let _arm = hooks::force(arm);
        let fx = Fixture::new(&NOTE_WITH_ASSETS);
        fs::write(fx.at("notes/keep.txt"), "kept").unwrap();
        let first = at(Point::Publish, || Ok(()));
        let second = at(Point::Publish, {
            let (taken, assets) = (fx.at("notes/draft.md"), fx.at("notes/assets"));
            move || {
                fs::write(taken, "theirs")?;
                match interference {
                    Interference::Nothing => Ok(()),
                    Interference::AddsAFile => fs::write(assets.join("theirs.txt"), "theirs"),
                    Interference::AppendsToAPlacedFile => {
                        use std::io::Write as _;
                        fs::OpenOptions::new()
                            .append(true)
                            .open(assets.join("a.png"))?
                            .write_all(b" and more")
                    }
                    Interference::ReplacesAPlacedFile => {
                        let sibling = assets.join("b.png.theirs");
                        fs::write(&sibling, "theirs")?;
                        fs::rename(sibling, assets.join("b.png"))
                    }
                }
            }
        });

        let error = fx.promote("notes").unwrap_err();

        assert!(
            first.get() && second.get(),
            "{case}: the other writer never acted"
        );
        assert_taken(&error, "notes/draft.md", &case);
        let mut kept = vec![("draft.md", "theirs"), ("keep.txt", "kept")];
        kept.extend_from_slice(survivors);
        assert_eq!(snapshot(&fx.at("notes")), tree(&kept), "{case}");
        fx.assert_draft_kept(&NOTE_WITH_ASSETS, &case);
        fx.assert_nothing_staged(&case);
    }

    #[test]
    fn a_merge_rollback_keeps_a_file_another_writer_added_inside_a_placed_directory() {
        merge_rollback_inside_a_placed_directory(
            Arm::Native,
            Interference::AddsAFile,
            &[("assets/theirs.txt", "theirs")],
        );
    }

    #[test]
    fn a_merge_rollback_keeps_a_placed_file_appended_to_and_withdraws_its_untouched_siblings() {
        merge_rollback_inside_a_placed_directory(
            Arm::Native,
            Interference::AppendsToAPlacedFile,
            &[("assets/a.png", "alpha and more")],
        );
    }

    #[test]
    fn a_merge_rollback_keeps_a_file_that_replaced_a_placed_file() {
        merge_rollback_inside_a_placed_directory(
            Arm::Native,
            Interference::ReplacesAPlacedFile,
            &[("assets/b.png", "theirs")],
        );
    }

    #[test]
    fn a_merge_rollback_removes_a_placed_directory_nobody_touched() {
        merge_rollback_inside_a_placed_directory(Arm::Native, Interference::Nothing, &[]);
    }

    const NOTE_WITH_MEDIA: [(&str, &str); 3] = [
        ("draft.md", "mine"),
        ("image.png", "png"),
        ("media/pasted.png", "pasted"),
    ];

    /// A draft with a directory inside a directory.
    const NOTE_WITH_NESTED_MEDIA: [(&str, &str); 3] = [
        ("draft.md", "mine"),
        ("media/deeper/raw.bin", "raw"),
        ("media/pasted.png", "pasted"),
    ];

    /// A promotion of `files` to `target`, beside a `notes/keep.txt`, syncs
    /// exactly the directories `expected` names under the workspace, in that
    /// order. Then the same promotion with the n-th of those syncs failing,
    /// for every n: it is taken back, `notes/` holds what it held, and the
    /// draft is kept.
    fn promotion_syncs(arm: Arm, files: &[(&str, &str)], target: &str, expected: &[&str]) {
        let case = format!("{arm:?}, {target}");
        let _arm = hooks::force(arm);
        let fx = Fixture::new(files);
        fs::write(fx.at("notes/keep.txt"), "kept").unwrap();
        let before = snapshot(&fx.at("notes"));
        let syncs = hooks::watch_syncs(None);

        fx.promote(target).unwrap();

        let want: Vec<_> = expected
            .iter()
            .map(|rel| {
                let dir = Dir::open_ambient_dir(fx.at(rel), cap_std::ambient_authority()).unwrap();
                file_identity::dir_node(&dir).unwrap()
            })
            .collect();
        assert_eq!(syncs.synced(), want, "{case}");
        assert!(!fx.draft.abs.exists(), "{case}: the draft is retired");
        drop(syncs);

        for fail_at in 0..expected.len() {
            let case = format!("{case}, sync {fail_at} fails");
            let fx = Fixture::new(files);
            fs::write(fx.at("notes/keep.txt"), "kept").unwrap();
            let syncs = hooks::watch_syncs(Some(fail_at));

            let error = fx.promote(target).unwrap_err();

            assert_eq!(syncs.synced().len(), fail_at + 1, "{case}");
            assert!(
                error.to_string().contains("injected sync failure"),
                "{case}: {error}"
            );
            assert_eq!(snapshot(&fx.at("notes")), before, "{case}");
            fx.assert_draft_kept(files, &case);
            fx.assert_nothing_staged(&case);
        }
    }

    #[test]
    fn a_single_file_promotion_syncs_its_parent_alone_and_a_failed_sync_keeps_the_draft() {
        promotion_syncs(Arm::Native, &NOTE, "notes/note.md", &["notes"]);
    }

    #[test]
    fn a_new_directory_promotion_syncs_children_before_parents_and_a_failed_sync_keeps_the_draft() {
        promotion_syncs(
            Arm::Native,
            &NOTE_WITH_NESTED_MEDIA,
            "notes/bundle",
            &[
                "notes/bundle/media/deeper",
                "notes/bundle/media",
                "notes/bundle",
                "notes",
            ],
        );
    }

    #[test]
    fn a_merge_syncs_what_it_placed_then_its_target_and_a_failed_sync_keeps_the_draft() {
        promotion_syncs(
            Arm::Native,
            &NOTE_WITH_NESTED_MEDIA,
            "notes",
            &["notes/media/deeper", "notes/media", "notes"],
        );
    }

    fn assert_conflict(error: &ChanError, case: &str) {
        assert!(
            matches!(
                error,
                ChanError::WriteConflict {
                    current_mtime_ns: None
                }
            ),
            "{case}: want WriteConflict, got {error:?}"
        );
    }

    /// Move `from` to `to` and make an empty directory at `from`, as
    /// another writer replacing a directory does.
    fn replace_directory(from: PathBuf, to: PathBuf) -> impl FnOnce() -> std::io::Result<()> {
        move || {
            fs::rename(&from, to)?;
            fs::create_dir(from)
        }
    }

    #[test]
    fn a_single_file_promotion_whose_parent_is_replaced_before_it_settles_keeps_the_draft() {
        let fx = Fixture::new(&NOTE);
        let replaced = at(
            Point::Promoted,
            replace_directory(fx.at("notes"), fx.at("saved")),
        );

        let error = fx.promote("notes/note.md").unwrap_err();

        assert!(replaced.get(), "the other writer never acted");
        assert_conflict(&error, "parent");
        assert_eq!(snapshot(&fx.at("notes")), tree(&[]));
        assert_eq!(snapshot(&fx.at("saved")), tree(&[]));
        fx.assert_draft_kept(&NOTE, "parent");
        fx.assert_nothing_staged("parent");
    }

    /// The new directory a promotion published is moved away and replaced
    /// before the promotion makes it durable: what the promotion placed is
    /// taken out of the moved directory, which stays where it was moved.
    fn new_directory_replaced_before_it_settles(arm: Arm, point: Point) {
        let case = format!("{arm:?}, {point:?}");
        let _arm = hooks::force(arm);
        let fx = Fixture::new(&NOTE_WITH_MEDIA);
        let replaced = at(
            point,
            replace_directory(fx.at("notes/bundle"), fx.at("notes/moved")),
        );

        let error = fx.promote("notes/bundle").unwrap_err();

        assert!(replaced.get(), "{case}: the other writer never acted");
        assert_conflict(&error, &case);
        assert_eq!(
            snapshot(&fx.at("notes")),
            tree(&[("bundle", "/"), ("moved", "/")]),
            "{case}"
        );
        fx.assert_draft_kept(&NOTE_WITH_MEDIA, &case);
        fx.assert_nothing_staged(&case);
    }

    #[test]
    fn a_new_directory_promotion_whose_directory_is_replaced_before_it_settles_keeps_the_draft() {
        new_directory_replaced_before_it_settles(Arm::Native, Point::Promoted);
    }

    /// Rename a file holding `text` over `target`, as an editor saves one.
    fn replace_file(target: PathBuf, text: &'static str) -> impl FnOnce() -> std::io::Result<()> {
        move || {
            let sibling = target.with_extension("theirs");
            fs::write(&sibling, text)?;
            fs::rename(sibling, target)
        }
    }

    /// Another file is renamed over a single-file promotion's target right
    /// after the publication gave it its name, before the look that
    /// identifies it: nothing proves the promoted file is there, so the
    /// promotion is refused and the other file kept.
    fn single_file_replaced_right_after_its_placement(arm: Arm) {
        let case = format!("{arm:?}");
        let _arm = hooks::force(arm);
        let fx = Fixture::new(&NOTE);
        let replaced = at(
            Point::Placed,
            replace_file(fx.at("notes/note.md"), "theirs"),
        );

        let error = fx.promote("notes/note.md").unwrap_err();

        assert!(replaced.get(), "{case}: the other writer never acted");
        assert_conflict(&error, &case);
        assert_eq!(
            snapshot(&fx.at("notes")),
            tree(&[("note.md", "theirs")]),
            "{case}"
        );
        fx.assert_draft_kept(&NOTE, &case);
        fx.assert_nothing_staged(&case);
    }

    #[test]
    fn a_single_file_promotion_refuses_a_file_replaced_right_after_its_placement() {
        single_file_replaced_right_after_its_placement(Arm::Native);
    }

    #[test]
    fn a_single_file_promotion_whose_file_is_replaced_before_it_settles_keeps_the_draft() {
        let fx = Fixture::new(&NOTE);
        let replaced = at(Point::Promoted, {
            let target = fx.at("notes/note.md");
            move || {
                let sibling = target.with_extension("theirs");
                fs::write(&sibling, "theirs")?;
                fs::rename(sibling, target)
            }
        });

        let error = fx.promote("notes/note.md").unwrap_err();

        assert!(replaced.get(), "the other writer never acted");
        assert_conflict(&error, "file");
        assert_eq!(snapshot(&fx.at("notes")), tree(&[("note.md", "theirs")]));
        fx.assert_draft_kept(&NOTE, "file");
        fx.assert_nothing_staged("file");
    }

    /// A directory the promotion placed inside the new one, holding no file
    /// of its own, is replaced before the promotion makes it durable: only
    /// its identity tells the settle it is not the directory placed.
    #[test]
    fn a_new_directory_promotion_whose_nested_directory_is_replaced_before_it_settles_keeps_the_draft(
    ) {
        let fx = Fixture::new(&NOTE_WITH_IMAGE);
        fs::create_dir(fx.draft.abs.join("empty")).unwrap();
        let replaced = at(
            Point::Promoted,
            replace_directory(fx.at("notes/bundle/empty"), fx.at("notes/bundle/old")),
        );

        let error = fx.promote("notes/bundle").unwrap_err();

        assert!(replaced.get(), "the other writer never acted");
        assert_conflict(&error, "nested");
        assert_eq!(
            snapshot(&fx.at("notes")),
            tree(&[("bundle/empty", "/"), ("bundle/old", "/")])
        );
        let mut kept = NOTE_WITH_IMAGE.to_vec();
        kept.push(("empty", "/"));
        fx.assert_draft_kept(&kept, "nested");
        fx.assert_nothing_staged("nested");
    }

    #[test]
    fn a_merge_whose_target_is_replaced_while_it_publishes_withdraws_from_the_moved_target() {
        let fx = Fixture::new(&NOTE_WITH_IMAGE);
        fs::write(fx.at("notes/keep.txt"), "kept").unwrap();
        let first = at(Point::Publish, || Ok(()));
        let replaced = at(Point::Publish, {
            let (notes, saved) = (fx.at("notes"), fx.at("saved"));
            move || {
                replace_directory(notes.clone(), saved)()?;
                fs::write(notes.join("theirs.txt"), "theirs")
            }
        });

        let error = fx.promote("notes").unwrap_err();

        assert!(
            first.get() && replaced.get(),
            "the other writer never acted"
        );
        assert_conflict(&error, "merge");
        assert_eq!(snapshot(&fx.at("notes")), tree(&[("theirs.txt", "theirs")]));
        assert_eq!(snapshot(&fx.at("saved")), tree(&[("keep.txt", "kept")]));
        fx.assert_draft_kept(&NOTE_WITH_IMAGE, "merge");
        fx.assert_nothing_staged("merge");
    }

    /// What this process holds open on a promotion's stage, read from
    /// `/proc/self/fd` by the path each descriptor resolves to: how many
    /// descriptors are on the stage directory itself, and the path of each
    /// one on anything below it. The stage is the one `.chan-write-` entry
    /// in `parent`, the target's parent, so what other tests of this process
    /// hold in their own directories is not counted.
    #[cfg(target_os = "linux")]
    fn open_on_the_stage(parent: &Path) -> std::io::Result<(usize, Vec<PathBuf>)> {
        let mut stages = Vec::new();
        for entry in fs::read_dir(parent)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(".chan-write-")
            {
                stages.push(entry.path().canonicalize()?);
            }
        }
        let [stage] = stages.as_slice() else {
            return Err(std::io::Error::other(format!(
                "want one stage in {}, found {stages:?}",
                parent.display()
            )));
        };
        let (mut on_stage, mut below) = (0, Vec::new());
        for fd in fs::read_dir("/proc/self/fd")? {
            // A descriptor another thread closed since the listing has no
            // link left to read.
            let Ok(path) = fs::read_link(fd?.path()) else {
                continue;
            };
            if path == *stage {
                on_stage += 1;
            } else if path.starts_with(stage) {
                below.push(path);
            }
        }
        Ok((on_stage, below))
    }

    /// Promote the draft of `fx` to `target`, whose parent is `parent`, and
    /// answer what the process held open on the promotion's stage at each of
    /// `points`, in the order they were reached.
    #[cfg(target_os = "linux")]
    fn open_on_the_stage_at(
        fx: &Fixture,
        target: &str,
        parent: PathBuf,
        points: &[Point],
    ) -> Vec<(Point, usize, Vec<PathBuf>)> {
        let seen = Rc::new(std::cell::RefCell::new(Vec::new()));
        let fired: Vec<_> = points
            .iter()
            .map(|&point| {
                at(point, {
                    let (seen, parent) = (Rc::clone(&seen), parent.clone());
                    move || {
                        seen.borrow_mut().push((point, open_on_the_stage(&parent)));
                        Ok(())
                    }
                })
            })
            .collect();

        fx.promote(target).unwrap();

        assert!(
            fired.iter().all(|fired| fired.get()),
            "{target}: a point was never reached"
        );
        seen.take()
            .into_iter()
            .map(|(point, held)| {
                let (on_stage, below) =
                    held.unwrap_or_else(|error| panic!("{target}, {point:?}: {error}"));
                (point, on_stage, below)
            })
            .collect()
    }

    /// A new-directory promotion holds nothing open below its stage while
    /// the staged tree is moved to the target, nor once it is published, and
    /// nothing on the stage itself then but the handle its guard removes it
    /// by: where an open directory cannot be moved or removed, a handle on
    /// the staged tree would refuse the move or leave the stage behind.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_directory_promotion_holds_nothing_open_below_its_stage_while_it_publishes() {
        let fx = Fixture::new(&NOTE_WITH_MEDIA);

        let held = open_on_the_stage_at(
            &fx,
            "notes/bundle",
            fx.at("notes"),
            &[Point::Publish, Point::Promoted],
        );

        for (point, on_stage, below) in &held {
            assert!(
                below.is_empty(),
                "{point:?}: held open below the stage: {below:?}"
            );
            if *point == Point::Promoted {
                assert!(*on_stage <= 1, "{point:?}: {on_stage} handles on the stage");
            }
        }
        assert!(!fx.draft.abs.exists(), "the draft is retired");
        fx.assert_nothing_staged("new directory");
    }

    /// A merge holds nothing open below its stage once it has published its
    /// entries, up to the stage's removal, and nothing on the stage itself
    /// but the handle its guard removes it by.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_merge_holds_nothing_open_below_its_stage_once_it_has_published() {
        let fx = Fixture::new(&NOTE_WITH_MEDIA);
        fs::write(fx.at("notes/keep.txt"), "kept").unwrap();

        let held = open_on_the_stage_at(&fx, "notes", fx.workspace.clone(), &[Point::Promoted]);

        for (point, on_stage, below) in &held {
            assert!(
                below.is_empty(),
                "{point:?}: held open below the stage: {below:?}"
            );
            assert!(*on_stage <= 1, "{point:?}: {on_stage} handles on the stage");
        }
        assert!(!fx.draft.abs.exists(), "the draft is retired");
        fx.assert_nothing_staged("merge");
    }

    #[test]
    fn a_merge_that_succeeds_leaves_no_stage_beside_its_target_and_retires_the_draft() {
        let fx = Fixture::new(&NOTE_WITH_MEDIA);
        fs::write(fx.at("notes/keep.txt"), "kept").unwrap();

        let report = fx.promote("notes").unwrap();

        assert_eq!(report.mode, DraftPromoteMode::DirectoryMerged);
        assert_eq!(
            snapshot(&fx.at("notes")),
            tree(&[
                ("draft.md", "mine"),
                ("image.png", "png"),
                ("keep.txt", "kept"),
                ("media/pasted.png", "pasted"),
            ])
        );
        assert!(!fx.draft.abs.exists(), "the draft is retired");
        fx.assert_nothing_staged("merge");
    }

    /// A merge whose last entry in name order, `media`, is taken by another
    /// writer after two entries were placed.
    #[test]
    fn a_merge_refused_midway_leaves_no_stage_beside_its_target_and_keeps_the_draft() {
        let fx = Fixture::new(&NOTE_WITH_MEDIA);
        fs::write(fx.at("notes/keep.txt"), "kept").unwrap();
        let placed = [at(Point::Publish, || Ok(())), at(Point::Publish, || Ok(()))];
        let taken = at(Point::Publish, {
            let media = fx.at("notes/media");
            move || fs::write(media, "theirs")
        });

        let error = fx.promote("notes").unwrap_err();

        assert!(
            placed.iter().all(|fired| fired.get()) && taken.get(),
            "the other writer never acted"
        );
        assert_taken(&error, "notes/media", "merge");
        assert_eq!(
            snapshot(&fx.at("notes")),
            tree(&[("keep.txt", "kept"), ("media", "theirs")])
        );
        fx.assert_draft_kept(&NOTE_WITH_MEDIA, "merge");
        fx.assert_nothing_staged("merge");
    }

    #[test]
    fn a_new_directory_promotion_that_fails_at_its_publication_leaves_no_stage_and_keeps_the_draft()
    {
        let fx = Fixture::new(&NOTE_WITH_MEDIA);
        let failed = at(Point::Publish, || {
            Err(std::io::Error::other("injected publication failure"))
        });

        let error = fx.promote("notes/bundle").unwrap_err();

        assert!(failed.get(), "the publication never failed");
        assert!(
            error.to_string().contains("injected publication failure"),
            "{error}"
        );
        assert_eq!(snapshot(&fx.at("notes")), tree(&[]));
        fx.assert_draft_kept(&NOTE_WITH_MEDIA, "new directory");
        fx.assert_nothing_staged("new directory");
    }

    /// Set `hook` at the promotion's `step` and answer a flag it raises when
    /// it runs.
    fn at_step(
        step: steps::Step,
        hook: impl FnOnce() -> std::io::Result<()> + 'static,
    ) -> Rc<Cell<bool>> {
        let fired = Rc::new(Cell::new(false));
        let flag = Rc::clone(&fired);
        steps::at(step, move || {
            flag.set(true);
            hook()
        });
        fired
    }

    /// Promote the draft of `fx`, which holds `files`, to `target` while
    /// another writer does `change` right after the promotion's last
    /// directory sync, before anything else is checked: the promotion is a
    /// write conflict, the draft is kept, and `notes/` holds `kept`.
    fn refused_after_the_last_sync(
        fx: &Fixture,
        files: &[(&str, &str)],
        target: &str,
        change: impl FnOnce() -> std::io::Result<()> + 'static,
        kept: &[(&str, &str)],
        case: &str,
    ) {
        let changed = at_step(steps::Step::Synced, change);

        let result = fx.promote(target);

        assert!(changed.get(), "{case}: the other writer never acted");
        fx.assert_draft_kept(files, case);
        match result {
            Ok(report) => panic!("{case}: the promotion finished: {report:?}"),
            Err(error) => assert_conflict(&error, case),
        }
        assert_eq!(snapshot(&fx.at("notes")), tree(kept), "{case}");
        fx.assert_nothing_staged(case);
    }

    #[test]
    fn a_single_file_promotion_whose_file_is_removed_after_the_last_sync_keeps_the_draft() {
        let fx = Fixture::new(&NOTE);
        let placed = fx.at("notes/note.md");
        refused_after_the_last_sync(
            &fx,
            &NOTE,
            "notes/note.md",
            move || fs::remove_file(placed),
            &[],
            "removed",
        );
    }

    #[test]
    fn a_single_file_promotion_whose_file_is_replaced_after_the_last_sync_keeps_both_files() {
        let fx = Fixture::new(&NOTE);
        refused_after_the_last_sync(
            &fx,
            &NOTE,
            "notes/note.md",
            replace_file(fx.at("notes/note.md"), "theirs"),
            &[("note.md", "theirs")],
            "replaced",
        );
    }

    #[test]
    fn a_new_directory_promotion_whose_directory_is_moved_or_replaced_after_the_last_sync_keeps_the_draft(
    ) {
        let fx = Fixture::new(&NOTE_WITH_MEDIA);
        let (bundle, moved) = (fx.at("notes/bundle"), fx.at("notes/moved"));
        refused_after_the_last_sync(
            &fx,
            &NOTE_WITH_MEDIA,
            "notes/bundle",
            move || fs::rename(bundle, moved),
            &[("moved", "/")],
            "moved away",
        );

        let fx = Fixture::new(&NOTE_WITH_MEDIA);
        refused_after_the_last_sync(
            &fx,
            &NOTE_WITH_MEDIA,
            "notes/bundle",
            replace_directory(fx.at("notes/bundle"), fx.at("notes/moved")),
            &[("bundle", "/"), ("moved", "/")],
            "replaced",
        );
    }

    #[test]
    fn a_new_directory_promotion_whose_inner_file_is_replaced_after_the_last_sync_keeps_the_draft()
    {
        let fx = Fixture::new(&NOTE_WITH_MEDIA);
        refused_after_the_last_sync(
            &fx,
            &NOTE_WITH_MEDIA,
            "notes/bundle",
            replace_file(fx.at("notes/bundle/image.png"), "theirs"),
            &[("bundle/image.png", "theirs")],
            "inner file",
        );
    }

    #[test]
    fn a_merge_whose_placed_child_is_removed_or_replaced_after_the_last_sync_keeps_the_draft() {
        let fx = Fixture::new(&NOTE_WITH_MEDIA);
        fs::write(fx.at("notes/keep.txt"), "kept").unwrap();
        let placed = fx.at("notes/image.png");
        refused_after_the_last_sync(
            &fx,
            &NOTE_WITH_MEDIA,
            "notes",
            move || fs::remove_file(placed),
            &[("keep.txt", "kept")],
            "child file removed",
        );

        let fx = Fixture::new(&NOTE_WITH_MEDIA);
        fs::write(fx.at("notes/keep.txt"), "kept").unwrap();
        refused_after_the_last_sync(
            &fx,
            &NOTE_WITH_MEDIA,
            "notes",
            replace_directory(fx.at("notes/media"), fx.at("notes/moved")),
            &[("keep.txt", "kept"), ("media", "/"), ("moved", "/")],
            "child directory replaced",
        );
    }

    /// Forces the arms without the native call, which only Unix has.
    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::PermissionsExt as _;

        #[test]
        fn without_the_native_call_a_single_file_promotion_keeps_a_file_put_at_its_target_late() {
            for arm in [Arm::Link, Arm::Copy] {
                single_file_target_taken_late(arm);
            }
        }

        #[test]
        fn a_single_file_promotion_keeps_the_draft_files_permission_bits_and_bytes() {
            for arm in [Arm::Native, Arm::Copy] {
                let case = format!("{arm:?}");
                let _arm = hooks::force(arm);
                let fx = Fixture::new(&NOTE);
                let source = fx.draft.abs.join("draft.md");
                fs::set_permissions(&source, fs::Permissions::from_mode(0o640)).unwrap();

                let report = fx.promote("notes/note.md").unwrap();

                assert_eq!(report.mode, DraftPromoteMode::File, "{case}");
                let target = fx.at("notes/note.md");
                assert_eq!(
                    fs::symlink_metadata(&target).unwrap().permissions().mode() & 0o7777,
                    0o640,
                    "{case}"
                );
                assert_eq!(
                    snapshot(&fx.at("notes")),
                    tree(&[("note.md", "mine")]),
                    "{case}"
                );
                assert!(!fx.draft.abs.exists(), "{case}: the draft is retired");
                fx.assert_nothing_staged(&case);
            }
        }

        #[test]
        fn a_directory_install_promotion_keeps_a_directory_or_file_put_at_its_target_late() {
            for foreign in [Foreign::EmptyDirectory, Foreign::File] {
                new_directory_target_taken_late(Arm::Link, foreign);
            }
        }

        #[test]
        fn a_directory_install_promotion_refuses_a_child_taken_while_it_runs_and_withdraws_what_it_placed(
        ) {
            let _arm = hooks::force(Arm::Link);
            let fx = Fixture::new(&NOTE_WITH_IMAGE);
            let first = at(Point::InstallFile, || Ok(()));
            let second = at(Point::InstallFile, {
                let child = fx.at("notes/bundle/image.png");
                move || fs::write(child, "theirs")
            });

            let error = fx.promote("notes/bundle").unwrap_err();

            assert!(first.get() && second.get(), "the other writer never acted");
            assert_taken(&error, "notes/bundle/image.png", "child");
            assert_eq!(
                snapshot(&fx.at("notes")),
                tree(&[("bundle/image.png", "theirs")]),
                "draft.md, placed first, is withdrawn"
            );
            fx.assert_draft_kept(&NOTE_WITH_IMAGE, "child");
            fx.assert_nothing_staged("child");
        }

        #[test]
        fn a_new_directory_promotion_installs_a_nested_tree_without_the_native_call() {
            let files = [
                ("draft.md", "mine"),
                ("media/deeper/raw.bin", "raw"),
                ("media/pasted.png", "pasted"),
            ];
            for arm in [Arm::Link, Arm::Copy] {
                let case = format!("{arm:?}");
                let _arm = hooks::force(arm);
                let fx = Fixture::new(&files);

                let report = fx.promote("notes/bundle").unwrap();

                assert_eq!(report.mode, DraftPromoteMode::DirectoryCreated, "{case}");
                assert_eq!(report.primary_path, "notes/bundle/draft.md", "{case}");
                assert_eq!(snapshot(&fx.at("notes/bundle")), tree(&files), "{case}");
                assert!(!fx.draft.abs.exists(), "{case}: the draft is retired");
                fx.assert_nothing_staged(&case);
            }
        }

        #[test]
        fn a_directory_install_promotion_syncs_children_before_parents_and_a_failed_sync_keeps_the_draft(
        ) {
            for arm in [Arm::Link, Arm::Copy] {
                promotion_syncs(
                    arm,
                    &NOTE_WITH_NESTED_MEDIA,
                    "notes/bundle",
                    &[
                        "notes/bundle/media/deeper",
                        "notes/bundle/media",
                        "notes/bundle",
                        "notes",
                    ],
                );
            }
        }

        #[test]
        fn a_directory_install_promotion_whose_root_is_replaced_while_it_installs_keeps_the_draft()
        {
            new_directory_replaced_before_it_settles(Arm::Link, Point::InstallFile);
        }

        /// A nested directory the install made is moved away and replaced
        /// before the install places its files: none of them lands in the
        /// replacement.
        #[test]
        fn a_directory_install_places_no_file_in_a_nested_directory_replaced_after_its_mkdir() {
            let _arm = hooks::force(Arm::Link);
            let fx = Fixture::new(&NOTE_WITH_MEDIA);
            let replaced = at(
                Point::InstallFile,
                replace_directory(fx.at("notes/bundle/media"), fx.at("notes/bundle/old")),
            );
            // What the replacement holds right after the install, failed or
            // not: a file placed there and taken back later still landed.
            let seen = Rc::new(std::cell::RefCell::new(Vec::new()));
            for point in [Point::InstallFailed, Point::Promoted] {
                hooks::at(point, {
                    let (seen, media) = (Rc::clone(&seen), fx.at("notes/bundle/media"));
                    move || {
                        seen.borrow_mut().push(snapshot(&media));
                        Ok(())
                    }
                });
            }

            let error = fx.promote("notes/bundle").unwrap_err();

            assert!(replaced.get(), "the other writer never acted");
            let seen = seen.borrow();
            assert!(
                !seen.is_empty() && seen.iter().all(Vec::is_empty),
                "the replacement held {seen:?}"
            );
            assert_conflict(&error, "nested");
            assert_eq!(
                snapshot(&fx.at("notes")),
                tree(&[("bundle/media", "/"), ("bundle/old", "/")])
            );
            fx.assert_draft_kept(&NOTE_WITH_MEDIA, "nested");
            fx.assert_nothing_staged("nested");
        }

        #[test]
        fn a_single_file_promotion_through_the_link_arm_refuses_a_file_replaced_right_after_its_link(
        ) {
            single_file_replaced_right_after_its_placement(Arm::Link);
        }

        /// Another file is renamed over a file the install just linked into
        /// place, before the look that identifies it: the install fails and
        /// takes back what it placed before, and the other file stays.
        #[test]
        fn a_directory_install_refuses_a_file_replaced_right_after_its_link() {
            for (placed_before, replaced) in [(0, "draft.md"), (1, "image.png")] {
                let case = format!("{replaced} replaced");
                let _arm = hooks::force(Arm::Link);
                let fx = Fixture::new(&NOTE_WITH_MEDIA);
                let earlier: Vec<_> = (0..placed_before)
                    .map(|_| at(Point::Placed, || Ok(())))
                    .collect();
                let fired = at(
                    Point::Placed,
                    replace_file(fx.at("notes/bundle").join(replaced), "theirs"),
                );

                let error = fx.promote("notes/bundle").unwrap_err();

                assert!(
                    fired.get() && earlier.iter().all(|fired| fired.get()),
                    "{case}: the other writer never acted"
                );
                assert_conflict(&error, &case);
                let kept = format!("bundle/{replaced}");
                assert_eq!(
                    snapshot(&fx.at("notes")),
                    tree(&[(kept.as_str(), "theirs")]),
                    "{case}"
                );
                fx.assert_draft_kept(&NOTE_WITH_MEDIA, &case);
                fx.assert_nothing_staged(&case);
            }
        }

        /// Through the copy arm, the promotion of `files` to `target` copies
        /// `copied_before` files untouched, and then another writer renames
        /// a file over the copy at `replaced` after it is written and synced,
        /// before it is proved: the promotion is a write conflict, what it
        /// placed is taken back, `notes/` holds `left`, and the draft is
        /// kept.
        fn copy_replaced_before_it_is_proved(
            files: &[(&str, &str)],
            target: &str,
            copied_before: usize,
            replaced: &str,
            left: &[(&str, &str)],
        ) {
            let case = format!("{target}, {replaced} replaced");
            let _arm = hooks::force(Arm::Copy);
            let fx = Fixture::new(files);
            let earlier: Vec<_> = (0..copied_before)
                .map(|_| at(Point::CopySynced, || Ok(())))
                .collect();
            let fired = at(Point::CopySynced, replace_file(fx.at(replaced), "theirs"));

            let error = fx.promote(target).unwrap_err();

            assert!(
                fired.get() && earlier.iter().all(|fired| fired.get()),
                "{case}: the other writer never acted"
            );
            assert_conflict(&error, &case);
            assert_eq!(snapshot(&fx.at("notes")), tree(left), "{case}");
            fx.assert_draft_kept(files, &case);
            fx.assert_nothing_staged(&case);
        }

        #[test]
        fn a_single_file_promotion_whose_copy_is_replaced_before_it_is_proved_is_a_write_conflict()
        {
            copy_replaced_before_it_is_proved(
                &NOTE,
                "notes/note.md",
                0,
                "notes/note.md",
                &[("note.md", "theirs")],
            );
        }

        #[test]
        fn a_directory_promotion_whose_copied_file_is_replaced_before_it_is_proved_is_a_write_conflict(
        ) {
            copy_replaced_before_it_is_proved(
                &NOTE_WITH_IMAGE,
                "notes/bundle",
                1,
                "notes/bundle/image.png",
                &[("bundle/image.png", "theirs")],
            );
        }

        #[test]
        fn a_merge_whose_copied_file_is_replaced_before_it_is_proved_is_a_write_conflict() {
            copy_replaced_before_it_is_proved(
                &NOTE_WITH_IMAGE,
                "notes",
                1,
                "notes/image.png",
                &[("image.png", "theirs")],
            );
        }

        fn mkfifo(path: &Path) -> std::io::Result<()> {
            use std::os::unix::ffi::OsStrExt as _;
            let path = std::ffi::CString::new(path.as_os_str().as_bytes())
                .map_err(std::io::Error::other)?;
            // SAFETY: `path` is a NUL-terminated string that outlives the call.
            if unsafe { libc::mkfifo(path.as_ptr(), 0o600) } == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        }

        /// A FIFO put at the target's parent name after the publication: a
        /// look that opened it would wait for a writer forever.
        #[test]
        fn a_promotion_whose_parent_is_replaced_by_a_fifo_answers_without_blocking() {
            let fx = Fixture::new(&NOTE);
            let (notes, saved) = (fx.at("notes"), fx.at("saved"));
            let (drafts, workspace) = (fx.drafts.clone(), fx.workspace.clone());
            let (done, answer) = std::sync::mpsc::channel();
            // On its own thread, so that a promotion blocked on the FIFO
            // fails the test instead of hanging it.
            std::thread::spawn(move || {
                let replaced = at(Point::Promoted, {
                    let notes = notes.clone();
                    move || {
                        fs::rename(&notes, saved)?;
                        mkfifo(&notes)
                    }
                });
                let result = promote(
                    &drafts,
                    &workspace,
                    &workspace.canonicalize().unwrap(),
                    "untitled-1",
                    "notes/note.md",
                );
                let _ = done.send((replaced.get(), result));
            });

            let (replaced, result) = answer
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("the promotion blocked on a FIFO at its parent's name");

            assert!(replaced, "the other writer never acted");
            assert_conflict(&result.unwrap_err(), "fifo");
            assert_eq!(snapshot(&fx.at("saved")), tree(&[]));
            fx.assert_draft_kept(&NOTE, "fifo");
        }

        /// Move the change time of the file at `path` and nothing else: its
        /// mode is set again to what it is until the change time reads
        /// differently, since a coarse clock can leave it on the same tick.
        fn touch_change_time(path: &Path) -> std::io::Result<()> {
            use std::os::unix::fs::MetadataExt as _;
            let before = fs::symlink_metadata(path)?;
            for _ in 0..400 {
                fs::set_permissions(path, before.permissions())?;
                let now = fs::symlink_metadata(path)?;
                if (now.ctime(), now.ctime_nsec()) != (before.ctime(), before.ctime_nsec()) {
                    assert_eq!(
                        (now.len(), now.mtime(), now.mtime_nsec()),
                        (before.len(), before.mtime(), before.mtime_nsec())
                    );
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(std::io::Error::other("the change time never moved"))
        }

        /// A placed file whose mode is set after the last sync is no longer
        /// known to be the file placed, though its length and modification
        /// time are: the promotion is refused, and the rollback, which judges
        /// by the change time too, leaves the file where it is.
        #[test]
        fn a_single_file_promotion_whose_file_changes_after_the_last_sync_by_its_change_time_alone_keeps_the_draft(
        ) {
            let fx = Fixture::new(&NOTE);
            let placed = fx.at("notes/note.md");
            refused_after_the_last_sync(
                &fx,
                &NOTE,
                "notes/note.md",
                move || touch_change_time(&placed),
                &[("note.md", "mine")],
                "change time",
            );
        }

        /// The settle judges a placed file by its change time too, so a file
        /// whose change time moved before the settle is refused there,
        /// before any directory is synced.
        #[test]
        fn a_placed_file_whose_change_time_moved_before_the_settle_is_refused_before_any_sync() {
            let fx = Fixture::new(&NOTE);
            let changed = at(Point::Promoted, {
                let placed = fx.at("notes/note.md");
                move || touch_change_time(&placed)
            });
            let syncs = hooks::watch_syncs(None);

            let result = fx.promote("notes/note.md");

            assert!(changed.get(), "the other writer never acted");
            assert_eq!(syncs.synced(), Vec::new(), "a directory was synced");
            fx.assert_draft_kept(&NOTE, "settle");
            match result {
                Ok(report) => panic!("the promotion finished: {report:?}"),
                Err(error) => assert_conflict(&error, "settle"),
            }
            assert_eq!(snapshot(&fx.at("notes")), tree(&[("note.md", "mine")]));
        }

        /// Each shape a promotion takes into `notes/sub`: a single file, a
        /// new directory, and a merge into `notes/sub` itself.
        const SHAPES: [(&str, &[(&str, &str)]); 3] = [
            ("notes/sub/note.md", &NOTE),
            ("notes/sub/bundle", &NOTE_WITH_IMAGE),
            ("notes/sub", &NOTE_WITH_IMAGE),
        ];

        /// The target's ancestor `notes/` is renamed and a symbolic link to
        /// a directory outside the workspace root takes its name, after the
        /// target was resolved and before anything is staged. The promotion
        /// works in the directory that was resolved, so nothing reaches the
        /// outside directory at any point, and its last check finds the
        /// parent's path leaving the root: the promotion is refused, what it
        /// placed is taken back, and the draft is kept.
        #[test]
        fn a_promotion_whose_ancestor_becomes_an_outbound_link_before_staging_writes_nothing_outside(
        ) {
            for (target, files) in SHAPES {
                let fx = Fixture::new(files);
                fs::create_dir(fx.at("notes/sub")).unwrap();
                let outside = fx.tmp.path().join("outside");
                fs::create_dir_all(outside.join("sub")).unwrap();
                let swapped = at_step(steps::Step::Resolved, {
                    let (notes, old) = (fx.at("notes"), fx.at("notes-old"));
                    let outside = outside.clone();
                    move || {
                        fs::rename(&notes, old)?;
                        std::os::unix::fs::symlink(outside, notes)
                    }
                });
                // What the outside directory holds once the promotion staged
                // and is about to publish, and once it published.
                let seen = Rc::new(std::cell::RefCell::new(Vec::new()));
                for point in [Point::Publish, Point::Promoted] {
                    let (seen, outside) = (Rc::clone(&seen), outside.clone());
                    hooks::at(point, move || {
                        seen.borrow_mut().push(snapshot(&outside));
                        Ok(())
                    });
                }

                let result = fx.promote(target);

                assert!(swapped.get(), "{target}: the other writer never acted");
                let empty = tree(&[("sub", "/")]);
                let seen = seen.borrow();
                assert!(
                    seen.len() == 2 && seen.iter().all(|seen| *seen == empty),
                    "{target}: the outside directory held {seen:?}"
                );
                assert_eq!(snapshot(&outside), empty, "{target}");
                fx.assert_draft_kept(files, target);
                match result {
                    Ok(report) => panic!("{target}: the promotion finished: {report:?}"),
                    Err(error) => assert_conflict(&error, target),
                }
                assert_eq!(
                    snapshot(&fx.at("notes-old")),
                    tree(&[("sub", "/")]),
                    "{target}: what was placed is taken back"
                );
                fx.assert_nothing_staged(target);
            }
        }

        /// The workspace root is renamed aside and a new empty directory
        /// takes its path after the target was resolved, before anything is
        /// staged. The promotion works through the handle it resolved, in
        /// the moved tree, and its last check finds the root's path naming
        /// another directory: the promotion is a write conflict, what it
        /// placed is taken back from the moved tree, nothing reaches the new
        /// directory, and the draft is kept.
        #[test]
        fn a_promotion_whose_root_is_replaced_before_staging_keeps_the_draft() {
            for (target, files) in SHAPES {
                let fx = Fixture::new(files);
                fs::create_dir(fx.at("notes/sub")).unwrap();
                let moved = fx.tmp.path().join("moved");
                let swapped = at_step(
                    steps::Step::Resolved,
                    replace_directory(fx.workspace.clone(), moved.clone()),
                );

                let result = fx.promote(target);

                assert!(swapped.get(), "{target}: the other writer never acted");
                fx.assert_draft_kept(files, target);
                match result {
                    Ok(report) => panic!("{target}: the promotion finished: {report:?}"),
                    Err(error) => assert_conflict(&error, target),
                }
                assert_eq!(
                    snapshot(&moved),
                    tree(&[("notes/sub", "/")]),
                    "{target}: what was placed is taken back"
                );
                assert_eq!(snapshot(&fx.workspace), tree(&[]), "{target}: new root");
                fx.assert_nothing_staged(target);
            }
        }

        /// The target's ancestor `notes/` is moved out of the workspace root
        /// after the publication, and a symbolic link to it takes its name:
        /// the parent's path still leads to the directory the promotion
        /// worked in, but only by leaving the root. The last check refuses
        /// it, what was placed is taken back where the directory now is, and
        /// the draft is kept.
        #[test]
        fn a_promotion_whose_ancestor_moves_outside_behind_a_link_before_its_last_check_keeps_the_draft(
        ) {
            for (target, files) in SHAPES {
                let fx = Fixture::new(files);
                fs::create_dir(fx.at("notes/sub")).unwrap();
                let outside = fx.tmp.path().join("outside");
                fs::create_dir(&outside).unwrap();
                let swapped = at(Point::Promoted, {
                    let (notes, moved) = (fx.at("notes"), outside.join("notes"));
                    move || {
                        fs::rename(&notes, &moved)?;
                        std::os::unix::fs::symlink(moved, notes)
                    }
                });

                let result = fx.promote(target);

                assert!(swapped.get(), "{target}: the other writer never acted");
                fx.assert_draft_kept(files, target);
                match result {
                    Ok(report) => panic!("{target}: the promotion finished: {report:?}"),
                    Err(error) => assert_conflict(&error, target),
                }
                assert_eq!(
                    snapshot(&outside),
                    tree(&[("notes/sub", "/")]),
                    "{target}: what was placed is taken back"
                );
                fx.assert_nothing_staged(target);
            }
        }

        #[test]
        fn a_merge_through_the_link_arm_whose_second_entry_is_taken_withdraws_the_first() {
            merge_second_entry_taken_late(Arm::Link);
        }

        #[test]
        fn a_merge_rollback_through_the_link_arm_keeps_a_file_added_inside_a_placed_directory() {
            merge_rollback_inside_a_placed_directory(
                Arm::Link,
                Interference::AddsAFile,
                &[("assets/theirs.txt", "theirs")],
            );
        }

        #[test]
        fn a_merge_rollback_through_the_link_arm_removes_a_placed_directory_nobody_touched() {
            merge_rollback_inside_a_placed_directory(Arm::Link, Interference::Nothing, &[]);
        }
    }

    /// The target `rel` under `root`, resolved through a capability over
    /// `root` as a facade resolves one.
    fn target_in(root: &Path, rel: &str) -> PromotionTarget {
        let dir = Dir::open_ambient_dir(root, cap_std::ambient_authority()).unwrap();
        PromotionTarget::resolve(root.join(rel), Path::new(rel), move |parent| {
            dir.open_dir(parent)
        })
        .unwrap()
    }

    fn self_promotion_is_refused(attachments: bool) {
        let root = TempDir::new().unwrap();
        let drafts = root.path().join(".Drafts");
        ensure_root(&drafts).unwrap();
        let draft = create_dir(&drafts, "untitled-1").unwrap();
        fs::write(draft.abs.join("draft.md"), "irreplaceable note").unwrap();
        if attachments {
            fs::write(draft.abs.join("image.png"), "image bytes").unwrap();
        }
        let target = draft.abs.join("note.md");
        let scan = scan_draft(&drafts, "untitled-1").unwrap();
        let result = promote_scanned(
            scan,
            &target_in(root.path(), ".Drafts/untitled-1/note.md"),
            ".Drafts/untitled-1/note.md",
        );
        eprintln!(
            "attachments={attachments}; promotion={result:?}; source={:?}; target exists={}",
            fs::read_to_string(draft.abs.join("draft.md")),
            target.exists()
        );
        assert!(matches!(result, Err(ChanError::DestinationInsideSource(_))));
        assert_eq!(
            fs::read_to_string(draft.abs.join("draft.md")).unwrap(),
            "irreplaceable note"
        );
        assert!(!target.exists());
        assert_eq!(
            fs::read_dir(&draft.abs).unwrap().count(),
            if attachments { 2 } else { 1 }
        );
        if attachments {
            assert_eq!(
                fs::read_to_string(draft.abs.join("image.png")).unwrap(),
                "image bytes"
            );
        }
    }

    #[test]
    fn promotion_refuses_its_own_single_file_draft() {
        self_promotion_is_refused(false);
    }

    #[test]
    fn promotion_refuses_its_own_attachment_draft() {
        self_promotion_is_refused(true);
    }

    #[test]
    fn workspace_promotion_refuses_other_drafts_and_parent_traversal() {
        let root = TempDir::new().unwrap();
        let drafts = root.path().join(".Drafts");
        ensure_root(&drafts).unwrap();
        let draft = create_dir(&drafts, "untitled-1").unwrap();
        let other = create_dir(&drafts, "untitled-2").unwrap();
        fs::write(draft.abs.join("draft.md"), "note").unwrap();
        let canon = root.path().canonicalize().unwrap();
        let result = promote(
            &drafts,
            root.path(),
            &canon,
            "untitled-1",
            ".Drafts/untitled-2/note.md",
        );
        assert!(matches!(result, Err(ChanError::DestinationInsideSource(_))));
        assert!(!other.abs.join("note.md").exists());
        assert!(promote(
            &drafts,
            root.path(),
            &canon,
            "untitled-1",
            "elsewhere/../.Drafts/untitled-1/note.md"
        )
        .is_err());
        assert_eq!(
            fs::read_to_string(draft.abs.join("draft.md")).unwrap(),
            "note"
        );
    }

    #[cfg(unix)]
    #[test]
    fn promotion_refuses_canonical_draft_aliases() {
        let root = TempDir::new().unwrap();
        let drafts = root.path().join("real-drafts");
        ensure_root(&drafts).unwrap();
        let draft = create_dir(&drafts, "untitled-1").unwrap();
        fs::write(draft.abs.join("draft.md"), "note").unwrap();
        let alias = root.path().join(".Drafts");
        // Relative, so a capability over the root follows it: one leaving
        // the root, as an absolute link reads, is refused before the
        // containment check this test is about.
        std::os::unix::fs::symlink("real-drafts", &alias).unwrap();
        let scan = scan_draft(&alias, "untitled-1").unwrap();
        assert!(matches!(
            promote_scanned(
                scan,
                &target_in(root.path(), "real-drafts/untitled-1/note.md"),
                "real-drafts/untitled-1/note.md"
            ),
            Err(ChanError::DestinationInsideSource(_))
        ));
        let scan = scan_draft(&drafts, "untitled-1").unwrap();
        assert!(matches!(
            promote_scanned(
                scan,
                &target_in(root.path(), ".Drafts/untitled-1/note.md"),
                ".Drafts/untitled-1/note.md"
            ),
            Err(ChanError::DestinationInsideSource(_))
        ));
        assert_eq!(
            fs::read_to_string(draft.abs.join("draft.md")).unwrap(),
            "note"
        );
        assert_eq!(fs::read_dir(&draft.abs).unwrap().count(), 1);
    }

    #[test]
    fn list_returns_empty_when_root_missing() {
        let td = TempDir::new().unwrap();
        let root = td.path().join("drafts");
        let drafts = list(&root).unwrap();
        assert!(drafts.is_empty());
    }

    #[test]
    fn create_dir_then_list_roundtrips() {
        let td = TempDir::new().unwrap();
        let root = td.path().join("drafts");
        ensure_root(&root).unwrap();
        let a = create_dir(&root, "untitled-1").unwrap();
        assert_eq!(a.name, "untitled-1");
        assert!(a.abs.is_dir());
        // An arbitrary non-`untitled` leaf name: the lister must not
        // assume the Cmd+N prefix.
        let b = create_dir(&root, "scratch-3").unwrap();
        assert!(b.abs.is_dir());

        let listed = list(&root).unwrap();
        assert_eq!(listed.len(), 2);
        // list() sorts; scratch-3 before untitled-1.
        assert_eq!(listed[0].name, "scratch-3");
        assert_eq!(listed[1].name, "untitled-1");
    }

    #[test]
    fn create_dir_rejects_traversal_and_separators() {
        let td = TempDir::new().unwrap();
        let root = td.path().join("drafts");
        ensure_root(&root).unwrap();
        assert!(create_dir(&root, "").is_err());
        assert!(create_dir(&root, "..").is_err());
        assert!(create_dir(&root, "a/b").is_err());
        assert!(create_dir(&root, "a\\b").is_err());
    }

    #[test]
    fn create_dir_rejects_existing() {
        let td = TempDir::new().unwrap();
        let root = td.path().join("drafts");
        ensure_root(&root).unwrap();
        create_dir(&root, "untitled-1").unwrap();
        assert!(create_dir(&root, "untitled-1").is_err());
    }

    #[test]
    fn preflight_reports_draft_with_no_primary_file() {
        let td = TempDir::new().unwrap();
        let root = td.path().join("drafts");
        ensure_root(&root).unwrap();
        let draft = create_dir(&root, "untitled-1").unwrap();
        // A subdirectory with no root-level file: nothing for the tab
        // to open, so preflight flags it broken.
        fs::create_dir_all(draft.abs.join("media")).unwrap();
        fs::write(draft.abs.join("media/pasted.png"), [1, 2, 3]).unwrap();

        let issues = preflight(&root).unwrap();

        assert_eq!(
            issues,
            vec![DraftIssue {
                name: "untitled-1".to_string(),
                message: "draft has no primary file".to_string(),
                source: Some(DraftIssueSource { draft_id: None }),
            }]
        );
    }

    #[test]
    fn preflight_reports_non_directory_draft_root() {
        let td = TempDir::new().unwrap();
        let root = td.path().join("drafts");
        ensure_root(&root).unwrap();
        fs::write(root.join("stray"), "not a draft").unwrap();

        let issues = preflight(&root).unwrap();

        assert_eq!(
            issues,
            vec![DraftIssue {
                name: "stray".to_string(),
                message: "draft root is not a directory".to_string(),
                source: None,
            }]
        );
    }

    #[test]
    fn list_skips_non_dir_entries() {
        let td = TempDir::new().unwrap();
        let root = td.path().join("drafts");
        ensure_root(&root).unwrap();
        create_dir(&root, "untitled-1").unwrap();
        fs::write(root.join("stray.txt"), b"not a draft").unwrap();
        let listed = list(&root).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "untitled-1");
    }

    #[test]
    fn inspect_classifies_single_file_and_dir_drafts() {
        let td = TempDir::new().unwrap();
        let root = td.path().join("drafts");
        ensure_root(&root).unwrap();
        let single = create_dir(&root, "untitled-1").unwrap();
        fs::write(single.abs.join("draft.md"), b"# hello\n").unwrap();
        let info = inspect(&root, "untitled-1").unwrap();
        assert_eq!(info.file_count, 1);
        assert!(!info.has_attachments);

        let workspace = create_dir(&root, "untitled-2").unwrap();
        fs::create_dir_all(workspace.abs.join("media")).unwrap();
        fs::write(workspace.abs.join("draft.md"), b"# hello\n").unwrap();
        fs::write(workspace.abs.join("media/pasted.png"), [1, 2, 3]).unwrap();
        let info = inspect(&root, "untitled-2").unwrap();
        assert_eq!(info.file_count, 2);
        assert_eq!(info.dir_count, 1);
        assert!(info.has_attachments);
    }

    #[test]
    fn inspect_marks_empty_draft_broken() {
        let td = TempDir::new().unwrap();
        let root = td.path().join("drafts");
        ensure_root(&root).unwrap();
        create_dir(&root, "untitled-1").unwrap();
        assert!(matches!(
            inspect(&root, "untitled-1"),
            Err(ChanError::DraftBroken { .. })
        ));
    }

    #[test]
    fn inspect_treats_a_single_non_markdown_file_as_a_single_file_draft() {
        let td = TempDir::new().unwrap();
        let root = td.path().join("drafts");
        ensure_root(&root).unwrap();
        let draft = create_dir(&root, "untitled-1").unwrap();
        fs::write(
            draft.abs.join("untitled-1.excalidraw"),
            br#"{"type":"excalidraw","elements":[]}"#,
        )
        .unwrap();

        let info = inspect(&root, "untitled-1").unwrap();

        assert_eq!(info.file_count, 1);
        assert!(!info.has_attachments);
    }

    #[test]
    fn promote_single_file_moves_a_diagram_leaf_to_target() {
        let td = TempDir::new().unwrap();
        let drafts_root = td.path().join("drafts");
        let workspace_root = td.path().join("workspace");
        ensure_root(&drafts_root).unwrap();
        fs::create_dir_all(workspace_root.join("notes")).unwrap();
        let draft = create_dir(&drafts_root, "untitled-1").unwrap();
        fs::write(
            draft.abs.join("untitled-1.excalidraw"),
            br#"{"type":"excalidraw","elements":[]}"#,
        )
        .unwrap();
        let workspace_root_canon = workspace_root.canonicalize().unwrap();

        let report = promote(
            &drafts_root,
            &workspace_root,
            &workspace_root_canon,
            "untitled-1",
            "notes/diagram.excalidraw",
        )
        .unwrap();

        assert_eq!(report.mode, DraftPromoteMode::File);
        assert!(!drafts_root.join("untitled-1").exists());
        assert_eq!(
            fs::read_to_string(workspace_root.join("notes/diagram.excalidraw")).unwrap(),
            r#"{"type":"excalidraw","elements":[]}"#
        );
    }

    #[test]
    fn promote_moves_directory_atomically() {
        let td = TempDir::new().unwrap();
        let drafts_root = td.path().join("drafts");
        let workspace_root = td.path().join("workspace");
        ensure_root(&drafts_root).unwrap();
        fs::create_dir_all(&workspace_root).unwrap();
        let draft = create_dir(&drafts_root, "untitled-1").unwrap();
        fs::write(draft.abs.join("draft.md"), b"# hello\n").unwrap();
        fs::write(draft.abs.join("image.png"), [1, 2, 3]).unwrap();

        let target = workspace_root.join("notes").join("untitled-1");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        let workspace_root_canon = workspace_root.canonicalize().unwrap();
        let report = promote(
            &drafts_root,
            &workspace_root,
            &workspace_root_canon,
            "untitled-1",
            "notes/untitled-1",
        )
        .unwrap();

        assert!(!drafts_root.join("untitled-1").exists());
        assert!(target.is_dir());
        assert!(target.join("draft.md").is_file());
        assert!(target.join("image.png").is_file());
        assert_eq!(report.mode, DraftPromoteMode::DirectoryCreated);
    }

    #[test]
    fn promote_single_file_moves_draft_md_to_target_file() {
        let td = TempDir::new().unwrap();
        let drafts_root = td.path().join("drafts");
        let workspace_root = td.path().join("workspace");
        ensure_root(&drafts_root).unwrap();
        fs::create_dir_all(workspace_root.join("notes")).unwrap();
        let draft = create_dir(&drafts_root, "untitled-1").unwrap();
        fs::write(draft.abs.join("draft.md"), b"# hello\n").unwrap();
        let workspace_root_canon = workspace_root.canonicalize().unwrap();

        let report = promote(
            &drafts_root,
            &workspace_root,
            &workspace_root_canon,
            "untitled-1",
            "notes/draft.md",
        )
        .unwrap();

        assert_eq!(report.mode, DraftPromoteMode::File);
        assert!(!drafts_root.join("untitled-1").exists());
        assert_eq!(
            fs::read_to_string(workspace_root.join("notes/draft.md")).unwrap(),
            "# hello\n"
        );
    }

    #[test]
    fn promote_draft_merges_into_existing_dir_without_clobber() {
        let td = TempDir::new().unwrap();
        let drafts_root = td.path().join("drafts");
        let workspace_root = td.path().join("workspace");
        ensure_root(&drafts_root).unwrap();
        fs::create_dir_all(workspace_root.join("notes")).unwrap();
        let draft = create_dir(&drafts_root, "untitled-1").unwrap();
        fs::write(draft.abs.join("draft.md"), b"# hello\n").unwrap();
        fs::write(draft.abs.join("pasted.png"), [1, 2, 3]).unwrap();
        let workspace_root_canon = workspace_root.canonicalize().unwrap();

        let report = promote(
            &drafts_root,
            &workspace_root,
            &workspace_root_canon,
            "untitled-1",
            "notes",
        )
        .unwrap();

        assert_eq!(report.mode, DraftPromoteMode::DirectoryMerged);
        assert!(!drafts_root.join("untitled-1").exists());
        assert!(workspace_root.join("notes/draft.md").is_file());
        assert!(workspace_root.join("notes/pasted.png").is_file());
    }

    #[test]
    fn promote_draft_rejects_nested_collision() {
        let td = TempDir::new().unwrap();
        let drafts_root = td.path().join("drafts");
        let workspace_root = td.path().join("workspace");
        ensure_root(&drafts_root).unwrap();
        fs::create_dir_all(workspace_root.join("notes")).unwrap();
        fs::write(workspace_root.join("notes/draft.md"), b"existing").unwrap();
        let draft = create_dir(&drafts_root, "untitled-1").unwrap();
        fs::write(draft.abs.join("draft.md"), b"# hello\n").unwrap();
        fs::write(draft.abs.join("pasted.png"), [1, 2, 3]).unwrap();
        let workspace_root_canon = workspace_root.canonicalize().unwrap();

        let err = promote(
            &drafts_root,
            &workspace_root,
            &workspace_root_canon,
            "untitled-1",
            "notes",
        )
        .unwrap_err();

        assert!(matches!(err, ChanError::PathAlreadyExists(_)));
        assert!(drafts_root.join("untitled-1").exists());
    }

    #[test]
    fn promote_rejects_target_escape() {
        let td = TempDir::new().unwrap();
        let drafts_root = td.path().join("drafts");
        let workspace_root = td.path().join("workspace");
        ensure_root(&drafts_root).unwrap();
        fs::create_dir_all(&workspace_root).unwrap();
        let draft = create_dir(&drafts_root, "untitled-1").unwrap();
        fs::write(draft.abs.join("draft.md"), b"# hello\n").unwrap();
        let workspace_root_canon = workspace_root.canonicalize().unwrap();

        let err = promote(
            &drafts_root,
            &workspace_root,
            &workspace_root_canon,
            "untitled-1",
            "../outside.md",
        )
        .unwrap_err();

        assert!(matches!(err, ChanError::PathEscape));
        assert!(drafts_root.join("untitled-1").exists());
    }

    #[test]
    fn discard_moves_draft_to_metadata_trash() {
        let td = TempDir::new().unwrap();
        let drafts_root = td.path().join("drafts");
        let trash_root = td.path().join("trash");
        ensure_root(&drafts_root).unwrap();
        let draft = create_dir(&drafts_root, "untitled-1").unwrap();
        fs::write(draft.abs.join("draft.md"), b"# hello\n").unwrap();

        discard(&drafts_root, &trash_root, "untitled-1").unwrap();

        assert!(!drafts_root.join("untitled-1").exists());
        let trashed = trash::list(&trash_root).unwrap();
        assert_eq!(trashed.len(), 1);
        assert_eq!(trashed[0].original_path, ".Drafts/untitled-1");
    }

    #[test]
    fn promote_rejects_when_target_exists() {
        let td = TempDir::new().unwrap();
        let drafts_root = td.path().join("drafts");
        let workspace_root = td.path().join("workspace");
        ensure_root(&drafts_root).unwrap();
        fs::create_dir_all(&workspace_root).unwrap();
        create_dir(&drafts_root, "untitled-1").unwrap();
        let target = workspace_root.join("untitled-1");
        fs::create_dir_all(&target).unwrap();
        let workspace_root_canon = workspace_root.canonicalize().unwrap();
        assert!(promote(
            &drafts_root,
            &workspace_root,
            &workspace_root_canon,
            "untitled-1",
            "untitled-1",
        )
        .is_err());
        assert!(drafts_root.join("untitled-1").exists());
    }

    #[test]
    fn promote_rejects_missing_draft() {
        let td = TempDir::new().unwrap();
        let drafts_root = td.path().join("drafts");
        let workspace_root = td.path().join("workspace");
        ensure_root(&drafts_root).unwrap();
        fs::create_dir_all(&workspace_root).unwrap();
        let workspace_root_canon = workspace_root.canonicalize().unwrap();
        assert!(promote(
            &drafts_root,
            &workspace_root,
            &workspace_root_canon,
            "ghost",
            "untitled-1",
        )
        .is_err());
    }
}

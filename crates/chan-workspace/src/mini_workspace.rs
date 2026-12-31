//! Metadata-free standalone file access over a capability root.
//!
//! `MiniWorkspace` is the filesystem face of the standalone Files
//! application: the same crate-private `RootedFs` core a `Workspace`
//! delegates to, with none of the workspace machinery around it. Opening
//! one registers nothing, creates no metadata, takes no workspace lock,
//! starts no indexer, and never opens a graph; a write made through it is
//! an external write to any real `Workspace` covering the same physical
//! file.
//!
//! The wire dialect is stricter than the workspace one: paths are UTF-8,
//! POSIX-separated, relative to the capability root, and never begin with
//! `/`; `""` identifies the root itself and is accepted only where a root
//! query makes sense. The capability root and the canonical start
//! directory are protected from delete and move, deletion covers only
//! regular files and empty directories, and symlinks are inert everywhere:
//! visible in listings, refused by every read, write, copy, move, and
//! delete.

use std::path::{Path, PathBuf};

use crate::drafts::PromotionTarget;
use crate::error::{ChanError, Result};
use crate::file_identity::{dir_at, file_at, FileId, NodeId};
use crate::fs_ops::{self, AtomicWriteKind, AtomicWriteSink, PathClass};
use crate::rooted_fs::{describe_cap_file_kind, ListPolicy, MoveRefused, RootedFs};
use crate::trash;
use crate::workspace::{
    BoundedFileReader, DirEntry, FileStat, TextReadEvent, WorkspacePath, WritableFile,
};

/// One standalone capability root plus its start directory. Cheap to share
/// behind an `Arc`; every method is `&self` and internally synchronized by
/// the filesystem alone.
pub struct MiniWorkspace {
    fs: RootedFs,
    /// Wire-relative canonical start directory (`home/user`), the protected
    /// sibling of the root itself.
    start_rel: String,
    /// Keeps the live capability-handle count bounded under descriptor
    /// pressure alongside real workspaces in the same process.
    _fd_permit: crate::fd_budget::WorkspacePermit,
}

impl MiniWorkspace {
    /// Open `root` as the capability root with `start` (an absolute path
    /// under it) as the protected start directory. Both must be existing
    /// real directories; `start` is canonicalized so the wire start path
    /// never travels through a symlink alias.
    pub fn open(root: &Path, start: &Path, transfer_max_bytes: u64) -> Result<Self> {
        let fd_permit = crate::fd_budget::acquire_workspace_permit()?;
        let fs = RootedFs::open(root.to_path_buf(), transfer_max_bytes)?;
        let start_canon = start
            .canonicalize()
            .map_err(|e| ChanError::io_with_context(e, "canonicalize start directory"))?;
        let start_meta = std::fs::symlink_metadata(&start_canon)
            .map_err(|e| ChanError::io_with_context(e, "stat start directory"))?;
        if !start_meta.is_dir() {
            return Err(ChanError::Io(format!(
                "start path is not a directory: {}",
                start_canon.display()
            )));
        }
        let start_rel = match start_canon.strip_prefix(fs.canonical_root()) {
            Ok(rel) => rel,
            Err(_) => {
                return Err(ChanError::Io(format!(
                    "start directory {} is outside the root {}",
                    start_canon.display(),
                    fs.canonical_root().display()
                )));
            }
        };
        if start_rel.to_str().is_none() {
            return Err(ChanError::Io(
                "start directory is not valid UTF-8".to_string(),
            ));
        }
        let start_rel = fs_ops::rel_path_text(start_rel)
            .trim_matches('/')
            .to_string();
        Ok(Self {
            fs,
            start_rel,
            _fd_permit: fd_permit,
        })
    }

    /// The capability root as opened (`/` in production).
    pub fn root(&self) -> &Path {
        self.fs.root()
    }

    /// Wire-relative canonical start directory (no leading slash; `""`
    /// when the start IS the root).
    pub fn start_rel(&self) -> &str {
        &self.start_rel
    }

    /// The opaque-byte write ceiling this root was opened with.
    pub fn transfer_max_bytes(&self) -> u64 {
        self.fs.transfer_max_bytes()
    }

    /// Validate one wire path: UTF-8 by construction, no leading `/` (an
    /// absolute path is refused rather than silently re-rooted), no NUL,
    /// no `..`, not empty. The stricter dialect exists because the root is
    /// the whole machine: an accepted `/etc/hosts` would resolve to the
    /// real file.
    fn wire_rel(&self, rel: &str) -> Result<String> {
        if rel.starts_with('/') {
            return Err(ChanError::PathEscape);
        }
        if rel.contains('\0') {
            return Err(ChanError::PathEscape);
        }
        let validated = fs_ops::validate_rel(rel)?;
        // Return the CANONICAL form, not the caller's spelling: every
        // downstream comparison (protected paths above all) would otherwise
        // read a raw string while the filesystem acts on the normalized one,
        // so `home/user/` or `home/./user` would slip past a guard keyed on
        // `home/user` and still resolve to it.
        Ok(fs_ops::rel_path_text(&validated))
    }

    /// Validate a wire directory query into its canonical form: `""` and
    /// `.` identify the root.
    fn wire_dir(&self, rel: &str) -> Result<String> {
        if rel.is_empty() || rel == "." {
            return Ok(String::new());
        }
        self.wire_rel(rel)
    }

    /// Whether `rel` is one of the two protected paths: the root itself or
    /// the canonical start directory.
    fn is_protected(&self, rel: &str) -> bool {
        rel.is_empty() || rel == self.start_rel
    }

    /// One-level listing: every ordinary UTF-8 entry including dotfiles
    /// and control dirs; symlinks visible, special nodes and atomic-write
    /// temporaries omitted, non-UTF-8 names skipped with a server-side
    /// warning.
    pub fn list(&self, rel: &str) -> Result<Vec<DirEntry>> {
        let rel = self.wire_dir(rel)?;
        let rel = rel.as_str();
        self.fs.list_with(
            rel,
            ListPolicy {
                hide_internal_top_level: false,
                skip_non_utf8: true,
            },
        )
    }

    /// lstat one wire path; `""` stats the root directory itself.
    pub fn stat(&self, rel: &str) -> Result<FileStat> {
        if self.wire_dir(rel)?.is_empty() {
            let meta = self.fs.dir().dir_metadata().map_err(ChanError::from)?;
            return Ok(crate::rooted_fs::file_stat_from_cap(&meta));
        }
        self.fs.stat(rel)
    }

    /// Classify a wire path for rendering: kind, permission, link count,
    /// symlink target. `""` classifies the root directory.
    pub fn classify(&self, rel: &str) -> Result<PathClass> {
        let rel = self.wire_dir(rel)?;
        let rel = rel.as_str();
        fs_ops::classify_path(self.fs.root(), rel)
    }

    /// Content-sniff whether `rel` is editable text.
    pub fn sniff_is_text(&self, rel: &str) -> bool {
        let Ok(rel) = self.wire_rel(rel) else {
            return false;
        };
        self.fs.sniff_is_text(&rel)
    }

    /// Raw byte read of one regular file.
    pub fn read(&self, rel: &str) -> Result<Vec<u8>> {
        let rel = self.wire_rel(rel)?;
        let rel = rel.as_str();
        self.fs.read(rel)
    }

    /// Buffered text read with the open-handle stat the CAS token derives
    /// from.
    pub fn read_text_with_stat(&self, rel: &str) -> Result<(String, FileStat)> {
        let rel = self.wire_rel(rel)?;
        let rel = rel.as_str();
        self.fs.read_text_with_stat(rel)
    }

    /// Streaming text read: `Meta`, UTF-8 `Chunk`s, `Done`; the callback
    /// returning false stops the read cleanly.
    pub fn read_text_with_stat_chunked<F>(
        &self,
        rel: &str,
        chunk_size: usize,
        on_event: F,
    ) -> Result<()>
    where
        F: FnMut(TextReadEvent<'_>) -> bool,
    {
        let rel = self.wire_rel(rel)?;
        let rel = rel.as_str();
        self.fs
            .read_text_with_stat_chunked(rel, chunk_size, on_event)
    }

    /// Bounded byte stream of one regular file (whole file).
    pub fn read_bytes_bounded(&self, rel: &str) -> Result<BoundedFileReader> {
        let rel = self.wire_rel(rel)?;
        let rel = rel.as_str();
        self.fs.read_bytes_bounded(rel)
    }

    /// Bounded byte stream of the window `[start, start+len)`.
    pub fn read_bytes_bounded_slice(
        &self,
        rel: &str,
        start: u64,
        len: u64,
    ) -> Result<BoundedFileReader> {
        let rel = self.wire_rel(rel)?;
        let rel = rel.as_str();
        self.fs.read_bytes_bounded_slice(rel, start, len)
    }

    /// Write preflight: existing targets must be writable regular files.
    pub fn ensure_writable(&self, rel: &str) -> Result<WritableFile> {
        let rel = self.wire_rel(rel)?;
        let rel = rel.as_str();
        self.fs.ensure_writable(rel)
    }

    /// Nanosecond-CAS text write; see `Workspace::write_text_if_unchanged`.
    pub fn write_text_if_unchanged(
        &self,
        rel: &str,
        expected_mtime_ns: Option<i64>,
        expected_disk: Option<&str>,
        content: &str,
    ) -> Result<()> {
        let rel = self.wire_rel(rel)?;
        let rel = rel.as_str();
        self.fs
            .write_text_if_unchanged(rel, expected_mtime_ns, expected_disk, content)
    }

    /// Unconditional atomic text write.
    pub fn write_text(&self, rel: &str, content: &str) -> Result<()> {
        let rel = self.wire_rel(rel)?;
        let rel = rel.as_str();
        self.fs.write_text(rel, content)
    }

    /// Atomic streamed write from caller-fed chunks.
    pub fn write_atomic_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        let rel = self.wire_rel(rel)?;
        let rel = rel.as_str();
        self.fs.write_atomic_stream(rel, kind, feed)
    }

    /// Streamed create from caller-fed chunks: the file takes its name only
    /// where nothing has it, so an entry at the path, there before the body
    /// or put there while it streamed, is kept and the answer is
    /// `PathAlreadyExists`. See `Workspace::create_atomic_stream`.
    pub fn create_atomic_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        let rel = self.wire_rel(rel)?;
        let rel = rel.as_str();
        self.fs.create_atomic_stream(rel, kind, feed)
    }

    /// Judge the regular file at `rel` for a replace that publishes after
    /// its body streams. See `Workspace::judge_file`.
    pub fn judge_file(&self, rel: &str) -> Result<crate::FileJudgment> {
        let rel = self.wire_rel(rel)?;
        let rel = rel.as_str();
        self.fs.judge_file(rel)
    }

    /// Streamed replace, judged before the body streams and published only
    /// while the path still names the judged file, unwritten; anything else
    /// there by then is kept and the answer is `WriteConflict`. See
    /// `Workspace::write_atomic_stream_judged`.
    pub fn write_atomic_stream_judged<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        let rel = self.wire_rel(rel)?;
        let rel = rel.as_str();
        self.fs.write_atomic_stream_judged(rel, kind, feed)
    }

    /// Create a file that must not exist yet, with optional text content.
    /// The file takes its name only where nothing has it, so an entry that
    /// appears at the path at any point before then is a conflict, never
    /// overwritten.
    pub fn create_file(&self, rel: &str, content: &str) -> Result<()> {
        self.wire_rel(rel)?;
        self.fs.create_text_new(rel, content)
    }

    /// Create a directory and the folders above it; the leaf must not exist
    /// yet. Only the leaf is made by an exclusive `mkdir`, so an entry that
    /// appears at the path at any point before it is `PathAlreadyExists`,
    /// never adopted.
    pub fn create_dir(&self, rel: &str) -> Result<()> {
        let rel = self.wire_rel(rel)?;
        self.fs.create_dir_new(&rel)
    }

    /// Permanently delete a regular file or an EMPTY directory. There is
    /// no trash behind this root and no recursive form: the refusals are
    /// the safety model. The class-specific syscall re-checks the shape at
    /// removal time, so a swap between validation and unlink can only
    /// remove a link itself, never what it points at.
    pub fn remove_safe(&self, rel: &str) -> Result<()> {
        let rel = self.wire_rel(rel)?;
        let rel = rel.as_str();
        if self.is_protected(rel) {
            return Err(ChanError::ProtectedPath(rel.to_string()));
        }
        let (dir, rel_path) = self.fs.resolve_io(rel)?;
        let meta = dir.symlink_metadata(&rel_path).map_err(ChanError::from)?;
        let ft = meta.file_type();
        if ft.is_symlink() || !(ft.is_file() || ft.is_dir()) {
            return Err(ChanError::SpecialFile {
                kind: describe_cap_file_kind(&ft).to_string(),
                path: rel_path,
            });
        }
        if ft.is_dir() {
            dir.remove_dir(&rel_path).map_err(|e| {
                if is_not_empty_error(&e) {
                    ChanError::DirectoryNotEmpty(rel.to_string())
                } else {
                    ChanError::from(e)
                }
            })
        } else {
            dir.remove_file(&rel_path).map_err(ChanError::from)
        }
    }

    /// Plain move: no link rewriting, no clobbering, both protected paths
    /// refused. The early existence check only gives a clean refusal before
    /// any parent is created; the rename itself refuses an existing
    /// destination, so one that appears after the check is a conflict too.
    /// Same-filesystem moves are one capability rename; a
    /// cross-device move copies the preflighted tree to a uniquely named
    /// temporary sibling of the destination, renames it into place, and
    /// removes the source only once the destination is complete.
    ///
    /// The two lanes differ on one case by construction: a rename relocates
    /// a directory wholesale, so symlinks inside it ride along untouched,
    /// while the copy lane refuses a tree containing one because it will
    /// not create symlinks to reproduce it. A move of such a directory
    /// therefore succeeds within a filesystem and is refused across one.
    pub fn move_plain(&self, from: &str, to: &str) -> Result<()> {
        let from = self.wire_rel(from)?;
        let from = from.as_str();
        let to = self.wire_rel(to)?;
        let to = to.as_str();
        if self.is_protected(from) || self.is_protected(to) {
            return Err(ChanError::ProtectedPath(from.to_string()));
        }
        self.fs.ensure_destination_outside_source(from, to)?;
        let (dir, from_path) = self.fs.resolve_io(from)?;
        let src_meta = dir.symlink_metadata(&from_path).map_err(ChanError::from)?;
        let src_ft = src_meta.file_type();
        if src_ft.is_symlink() || !(src_ft.is_dir() || src_ft.is_file()) {
            return Err(ChanError::SpecialFile {
                kind: describe_cap_file_kind(&src_ft).to_string(),
                path: from_path,
            });
        }
        let (_, to_path) = self.fs.resolve_io(to)?;
        if dir.symlink_metadata(&to_path).is_ok() {
            return Err(ChanError::PathAlreadyExists(to.to_string()));
        }
        if let Some(parent) = to_path.parent() {
            if !parent.as_os_str().is_empty() {
                dir.create_dir_all(parent).map_err(ChanError::from)?;
            }
        }
        #[cfg(test)]
        race_window::open();
        match self.fs.move_entry(&from_path, &to_path) {
            Ok(()) => Ok(()),
            Err(MoveRefused::Io(e)) if e.kind() == std::io::ErrorKind::CrossesDevices => {
                self.move_across_devices(from, to)
            }
            Err(refused) => Err(refused.into_error(to)),
        }
    }

    /// Plain copy: destination must not exist, the whole source tree is
    /// preflighted (readable, regular files and directories only), and the
    /// copy is built in a uniquely named stage beside the destination and
    /// renamed to the final name only when complete: the stage itself for a
    /// directory, and for a single file the file inside it, staged under the
    /// destination's own name. A failure removes only that stage, never a
    /// pre-existing destination.
    pub fn copy_plain(&self, from: &str, to: &str) -> Result<()> {
        let from = self.wire_rel(from)?;
        let from = from.as_str();
        let to = self.wire_rel(to)?;
        let to = to.as_str();
        if self.is_protected(from) || self.is_protected(to) {
            return Err(ChanError::ProtectedPath(from.to_string()));
        }
        self.fs.ensure_destination_outside_source(from, to)?;
        let (dir, to_path) = self.fs.resolve_io(to)?;
        if dir.symlink_metadata(&to_path).is_ok() {
            return Err(ChanError::PathAlreadyExists(to.to_string()));
        }
        self.stage_tree_copy(from, to, None)
    }

    /// Finder-style collision-free destination name for pasting `name`
    /// into `dest_dir`.
    pub fn resolve_free_name(&self, dest_dir: &str, name: &str) -> Result<String> {
        let dest_dir = self.wire_dir(dest_dir)?;
        let dest_dir = dest_dir.as_str();
        self.fs.resolve_free_name(dest_dir, name)
    }

    /// Resolve a wire path as an externally supplied WRITE TARGET (draft
    /// promotion): the full wire dialect applies (an absolute spelling is
    /// refused rather than silently re-rooted, which matters because
    /// `fs_ops::validate_rel` alone trims a leading `/`), the canonical
    /// spelling is returned for downstream reports, and every EXISTING
    /// component on the path is required to be a real file or directory.
    /// The workspace lane's canonical-root check is vacuous over a `/`
    /// root, so symlink inertness has to be enforced per component here;
    /// this is deliberately stricter than the workspace promote lane. The
    /// target's parent must exist, and is opened here from the capability
    /// root's handle one name at a time, none of them followed if it is a
    /// link: a capability open follows a link that stays inside the root,
    /// which under a `/` root can lead to any directory, so an ancestor
    /// swapped for one after the look above would otherwise be followed.
    /// The ancestors on the way are only passed through, and on Linux,
    /// Android and FreeBSD their opens ask no read permission, so an ancestor this
    /// process may search but not list, as a directory above a home
    /// directory can be, does not stop the promotion. The parent's own name
    /// is opened readable, since the promotion stages in and syncs it; a
    /// parent that is the root is the root handle itself.
    /// The promotion works through that parent and opens it again the same
    /// way before the draft is retired, each time after a look that the
    /// root's path still names the root handle; the leaf may be missing,
    /// and an existing leaf is left to the no-clobber and merge semantics
    /// to judge.
    ///
    /// The protected paths are untouched by design: the root spelling is
    /// unreachable through the wire dialect, and the start directory as a
    /// target means merging INTO the home directory, which mutates
    /// nothing about the directory itself.
    pub fn resolve_write_target(&self, rel: &str) -> Result<(String, PromotionTarget)> {
        let rel = self.wire_rel(rel)?;
        let (dir, rel_path) = self.fs.resolve_io(&rel)?;
        let mut probe = PathBuf::new();
        for component in rel_path.components() {
            probe.push(component);
            match dir.symlink_metadata(&probe) {
                Ok(meta) => {
                    let ft = meta.file_type();
                    if ft.is_symlink() || !(ft.is_dir() || ft.is_file()) {
                        return Err(ChanError::SpecialFile {
                            kind: describe_cap_file_kind(&ft).to_string(),
                            path: probe,
                        });
                    }
                }
                // Deepest existing ancestor passed; a missing parent is
                // refused as the parent is opened below.
                Err(_) => break,
            }
        }
        #[cfg(test)]
        crate::drafts::steps::reached(crate::drafts::steps::Step::Checked)?;
        let abs = self.fs.canonical_root().join(&rel_path);
        let root_path = self.fs.root().to_path_buf();
        let target = PromotionTarget::resolve(abs, &rel_path, move |parent| {
            RootedFs::ensure_path_names_root(&root_path, &dir)?;
            crate::drafts::open_lookup_base(&dir, parent)
        })?;
        Ok((rel, target))
    }

    /// Resolve a wire directory to its real absolute path for a PTY start
    /// directory. Requires a real, non-symlink directory.
    pub fn resolve_directory(&self, rel: &str) -> Result<PathBuf> {
        let rel = self.wire_dir(rel)?;
        let rel = rel.as_str();
        if rel.is_empty() {
            return Ok(self.fs.canonical_root().to_path_buf());
        }
        match self.fs.classify_workspace_path(rel)? {
            WorkspacePath::Directory(_) => Ok(self.fs.canonical_root().join(rel)),
            WorkspacePath::Missing => Err(ChanError::Io(format!("no such directory: {rel}"))),
            other => Err(ChanError::Io(format!(
                "not a plain directory: {rel} ({other:?})"
            ))),
        }
    }

    /// Convert an absolute host path (a PTY's reported cwd) back to the
    /// wire form when it sits under the root and is valid UTF-8.
    pub fn wire_path_from_absolute(&self, path: &Path) -> Option<String> {
        let rel = path.strip_prefix(self.fs.canonical_root()).ok()?;
        rel.to_str()?;
        Some(fs_ops::rel_path_text(rel).trim_matches('/').to_string())
    }

    /// Cross-device move fallback; see [`Self::move_plain`]. The source is
    /// removed only after the destination tree is complete and renamed, and
    /// only what the copy took, as it was when copied
    /// ([`Self::remove_copied`]): a file changed since, or anything that
    /// arrived in the source while the copy ran, stays there with the folders
    /// above it, and the move answers an error saying both trees remain, as
    /// a source-removal failure does. A source tree holding an entry with the
    /// trash's hidden name is refused before anything is copied; see
    /// [`Self::refuse_trash_tombstones`].
    fn move_across_devices(&self, from: &str, to: &str) -> Result<()> {
        // Repeated from `move_plain` rather than assumed from it: this lane
        // is the one that actually recurses, and it is reachable on its own.
        self.fs.ensure_destination_outside_source(from, to)?;
        self.refuse_trash_tombstones(from)?;
        let mut copied = Vec::new();
        self.stage_tree_copy(from, to, Some(&mut copied))?;
        match self.remove_copied(&copied) {
            Ok(true) => Ok(()),
            Ok(false) => Err(ChanError::Io(format!(
                "cross-device move copied {from} to {to}, but what changed or arrived in the \
                 source while it was copied stays there; both source and destination remain"
            ))),
            Err(error) => {
                let message = format!(
                    "cross-device move copied {from} to {to}, but removing the source failed: \
                     {error}; both source and destination remain"
                );
                Err(if matches!(error, ChanError::NotFound(_)) {
                    ChanError::NotFound(message)
                } else {
                    ChanError::Io(message)
                })
            }
        }
    }

    /// Remove from the source what a cross-device move copied, `copied` in
    /// the order the copy met it (each folder before what it holds), so the
    /// deepest go first: a file only while its name holds the file the copy
    /// looked at, with every mark it had (length, modification and change
    /// times); a folder by
    /// `rmdir`, which removes none that still holds anything, only while its
    /// name holds the folder the copy listed; a writer's temporary the copy
    /// left out, whole, only while it is what the copy listed. Answers
    /// whether all of it went: anything else stays, and so does every folder
    /// above it. An entry gone already is fine. What stays open is the
    /// window between each look and its removal, two adjacent calls.
    fn remove_copied(&self, copied: &[Copied]) -> Result<bool> {
        let mut whole = true;
        for entry in copied.iter().rev() {
            let rel_path = self.fs.rel(&entry.rel)?;
            let (parent, leaf) = match self.fs.removal_parent(&rel_path) {
                Ok(found) => found,
                Err(ChanError::NotFound(_)) => continue,
                Err(error) => return Err(error),
            };
            let still = match entry.look {
                Look::File(file) => file_at(&parent, leaf).map(|now| now == Some(file)),
                Look::Folder(folder) => dir_at(&parent, leaf).map(|now| now == Some(folder)),
            };
            let removed = match still {
                Ok(true) => match entry.look {
                    Look::File(_) => parent.remove_file(leaf),
                    Look::Folder(_) if entry.temporary => parent.remove_dir_all(leaf),
                    Look::Folder(_) => parent.remove_dir(leaf),
                },
                Ok(false) => {
                    whole = false;
                    continue;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(fs_ops::map_cap_err(error, &rel_path)),
            };
            match removed {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                    whole = false;
                }
                Err(error) => return Err(fs_ops::map_cap_err(error, &rel_path)),
            }
        }
        Ok(whole)
    }

    /// What the source entry `rel` is now, for [`Copied`]: a regular file
    /// with its marks, or a folder; `None` for anything else.
    fn look_copied(&self, rel: &str) -> Result<Option<Look>> {
        let rel_path = self.fs.rel(rel)?;
        let (parent, leaf) = self.fs.removal_parent(&rel_path)?;
        let mapped = |error| fs_ops::map_cap_err(error, &rel_path);
        if let Some(folder) = dir_at(&parent, leaf).map_err(mapped)? {
            return Ok(Some(Look::Folder(folder)));
        }
        Ok(file_at(&parent, leaf).map_err(mapped)?.map(Look::File))
    }

    /// Record the source entry `rel` in `copied`, as it is now, before it is
    /// copied (or, `temporary`, left out as a writer's temporary). Anything
    /// that is neither a regular file nor a folder, or is gone already, is
    /// not recorded, so a move leaves it.
    fn record_copied(
        &self,
        copied: Option<&mut Vec<Copied>>,
        rel: &str,
        temporary: bool,
    ) -> Result<()> {
        let Some(copied) = copied else {
            return Ok(());
        };
        match self.look_copied(rel) {
            Ok(Some(look)) => copied.push(Copied {
                rel: rel.to_string(),
                look,
                temporary,
            }),
            Ok(None) | Err(ChanError::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    /// Refuse, with `ProtectedPath` naming the first one found (spelled
    /// `<from>/<names below it>`), a folder `from` that holds, at any depth,
    /// an entry whose name begins with `trash::TOMBSTONE_PREFIX`: a folder
    /// or file a workspace is moving to the trash at that moment. The copy
    /// leaves reserved names out and the move then removes the source tree,
    /// so going on would destroy a delete in flight, perhaps the only copy
    /// of what it moves. Every folder below `from` is read, reserved ones
    /// included, and none is entered through a link; a file `from` holds
    /// nothing. A folder that cannot be read is refused as the copy's
    /// preflight refuses it. A hidden name made after this walk is not seen.
    fn refuse_trash_tombstones(&self, from: &str) -> Result<()> {
        let (dir, from_path) = self.fs.resolve_io(from)?;
        if !dir
            .symlink_metadata(&from_path)
            .map_err(ChanError::from)?
            .is_dir()
        {
            return Ok(());
        }
        let mut folders = vec![(from_path, from.to_string())];
        while let Some((path, spelled)) = folders.pop() {
            let entries = dir.read_dir(&path).map_err(|e| {
                ChanError::io_with_context(e, format!("unreadable source directory {spelled}"))
            })?;
            for entry in entries {
                let entry = entry.map_err(ChanError::from)?;
                let name = entry.file_name();
                let shown = name.to_string_lossy();
                let child = format!("{spelled}/{shown}");
                if shown.starts_with(trash::TOMBSTONE_PREFIX) {
                    return Err(ChanError::ProtectedPath(child));
                }
                if entry.file_type().map_err(ChanError::from)?.is_dir() {
                    folders.push((path.join(&name), child));
                }
            }
        }
        Ok(())
    }

    /// Stage a copy of `from` in a uniquely named stage directory beside `to`
    /// and rename it, or for a single file the file inside it, into place
    /// once complete. The whole source tree is
    /// preflighted first; a failure at any later step, or an unwind, removes
    /// only the stage and never creates `to`. A single file is staged under
    /// the destination's own name inside the stage, so the atomic writer's
    /// editable-text UTF-8 check keys on a name that classifies like `to`.
    /// The final rename refuses an existing `to`: a copy can run for minutes,
    /// and whatever appeared at the destination meanwhile is kept and
    /// answered as a conflict.
    ///
    /// `copied`, where given, receives each source entry the copy takes, as
    /// it was when taken, for a move to remove ([`Self::remove_copied`]).
    fn stage_tree_copy(
        &self,
        from: &str,
        to: &str,
        mut copied: Option<&mut Vec<Copied>>,
    ) -> Result<()> {
        self.fs.preflight_tree(from, false)?;
        let (dir, from_path) = self.fs.resolve_io(from)?;
        let (_, to_path) = self.fs.resolve_io(to)?;
        let source = dir.symlink_metadata(&from_path).map_err(ChanError::from)?;
        if source.is_file() {
            self.record_copied(copied.as_deref_mut(), from, false)?;
            #[cfg(test)]
            race_window::open();
            return self.fs.copy_file_exclusive(&from_path, &to_path, to, to);
        }
        let stage = self.fs.create_copy_stage(&to_path, to)?;
        if let Err(error) = self.copy_tree_plain(from, stage.name(), copied) {
            return Err(stage.discard(error));
        }
        #[cfg(test)]
        race_window::open();
        if let Err(error) = self.fs.publish_copy(stage.rel(), &to_path, to) {
            return Err(stage.discard(error));
        }
        stage.published();
        Ok(())
    }

    /// Copy the preflighted tree at `from` to `to` inside a copy stage,
    /// preserving the atomic per-file write posture; `to` itself may already
    /// exist. Each entry is recorded in `copied`, where given, before it is
    /// copied, and so is each writer's temporary the copy leaves out; the
    /// trash's hidden name is left out and not recorded, so a move never
    /// removes one, even one made after its first look.
    fn copy_tree_plain(
        &self,
        from: &str,
        to: &str,
        mut copied: Option<&mut Vec<Copied>>,
    ) -> Result<()> {
        let (dir, from_path) = self.fs.resolve_io(from)?;
        let meta = dir.symlink_metadata(&from_path).map_err(ChanError::from)?;
        self.record_copied(copied.as_deref_mut(), from, false)?;
        if meta.is_dir() {
            self.fs.create_dir(to)?;
            for entry in dir.read_dir(&from_path).map_err(ChanError::from)? {
                let entry = entry.map_err(ChanError::from)?;
                let name = entry.file_name();
                if fs_ops::is_atomic_write_temp_name(&name.to_string_lossy()) {
                    if let Some(temporary) = name
                        .to_str()
                        .filter(|name| !name.starts_with(trash::TOMBSTONE_PREFIX))
                    {
                        self.record_copied(
                            copied.as_deref_mut(),
                            &format!("{from}/{temporary}"),
                            true,
                        )?;
                    }
                    continue;
                }
                let Some(name) = name.to_str().map(str::to_owned) else {
                    return Err(ChanError::Io(format!(
                        "source tree under {from} contains a non-UTF-8 name"
                    )));
                };
                self.copy_tree_plain(
                    &format!("{from}/{name}"),
                    &format!("{to}/{name}"),
                    copied.as_deref_mut(),
                )?;
            }
            return Ok(());
        }
        self.fs.copy_file_stream(from, to)
    }
}

/// A source entry a cross-device move copied, or left out as a writer's
/// temporary, as it was when the copy met it ([`MiniWorkspace::remove_copied`]).
struct Copied {
    rel: String,
    look: Look,
    /// A writer's temporary the copy left out, which goes with the source.
    temporary: bool,
}

/// Which entry a [`Copied`] was.
#[derive(Clone, Copy)]
enum Look {
    /// A regular file, with the marks a write moves.
    File(FileId),
    /// A folder.
    Folder(NodeId),
}

fn is_not_empty_error(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::DirectoryNotEmpty
}

/// Test-only pause between a move or copy's destination check and the
/// rename that commits it. A test installs a closure here to create the
/// destination inside that window, which is the race a check-then-rename
/// loses; the closure runs once, on the thread that set it.
#[cfg(test)]
mod race_window {
    use std::cell::RefCell;

    type Hook = Box<dyn FnOnce()>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(super) fn set(hook: impl FnOnce() + 'static) {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn open() {
        if let Some(hook) = HOOK.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs as stdfs;

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        mini: MiniWorkspace,
    }

    /// A temp root standing in for `/`, with `home/user` as the protected
    /// start directory. No test touches the host filesystem root.
    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_path_buf();
        stdfs::create_dir_all(root.join("home/user")).unwrap();
        let mini =
            MiniWorkspace::open(&root, &root.join("home/user"), 10 * 1024 * 1024).expect("open");
        Fixture {
            _tmp: tmp,
            root,
            mini,
        }
    }

    #[test]
    fn plain_directory_copy_omits_atomic_write_temporaries() {
        let fx = fixture();
        for dir in ["source/nested", "source/.git", "source/.chan", "source/.hg"] {
            stdfs::create_dir_all(fx.root.join(dir)).unwrap();
        }
        for name in [
            ".CHAN-WRITE-user",
            ".chan-writer",
            ".hidden",
            ".git/user.bin",
            ".chan/user.bin",
            ".hg/user.bin",
        ] {
            stdfs::write(fx.root.join("source").join(name), b"user").unwrap();
        }
        fx.mini
            .write_atomic_stream("source/nested/save.bin", AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"partial")?;
                let temporary = stdfs::read_dir(fx.root.join("source/nested"))
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .file_name();
                assert!(fs_ops::is_atomic_write_temp_name(
                    &temporary.to_string_lossy()
                ));
                let stage = fx.root.join("source").join(temporary);
                stdfs::create_dir(&stage).unwrap();
                stdfs::write(stage.join("partial.bin"), b"partial").unwrap();
                fx.mini.copy_plain("source", "target").unwrap();
                let mut names: Vec<_> = stdfs::read_dir(fx.root.join("target"))
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .collect();
                names.sort();
                assert_eq!(
                    names,
                    [
                        ".CHAN-WRITE-user",
                        ".chan",
                        ".chan-writer",
                        ".git",
                        ".hg",
                        ".hidden",
                        "nested"
                    ],
                    "a plain copy retains user entries but not reserved stage directories"
                );
                assert_eq!(
                    stdfs::read_dir(fx.root.join("target/nested"))
                        .unwrap()
                        .count(),
                    0,
                    "a plain copy must omit the live atomic-write temporary"
                );
                for name in [".git/user.bin", ".chan/user.bin", ".hg/user.bin"] {
                    assert_eq!(
                        stdfs::read(fx.root.join("target").join(name)).unwrap(),
                        b"user"
                    );
                }
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn open_reports_start_rel_and_rejects_bad_starts() {
        let fx = fixture();
        assert_eq!(fx.mini.start_rel(), "home/user");

        let missing = MiniWorkspace::open(&fx.root, &fx.root.join("nope"), 1024);
        assert!(missing.is_err(), "missing start directory is refused");

        stdfs::write(fx.root.join("plain.txt"), "x").unwrap();
        let file = MiniWorkspace::open(&fx.root, &fx.root.join("plain.txt"), 1024);
        assert!(file.is_err(), "a file start is refused");

        let outside = tempfile::tempdir().unwrap();
        let escaped = MiniWorkspace::open(&fx.root, outside.path(), 1024);
        assert!(escaped.is_err(), "a start outside the root is refused");
    }

    #[test]
    fn wire_rel_uses_slashes_between_components() {
        let fx = fixture();
        assert_eq!(
            fx.mini.wire_rel("./home//user/./note.md").unwrap(),
            "home/user/note.md"
        );
        #[cfg(windows)]
        assert_eq!(fx.mini.wire_rel(r"home\user").unwrap(), fx.mini.start_rel());
        #[cfg(unix)]
        assert_eq!(fx.mini.wire_rel(r"home\user").unwrap(), r"home\user");
    }

    #[test]
    fn wire_path_from_absolute_uses_slashes_between_components() {
        let fx = fixture();
        let root = fx.mini.fs.canonical_root();
        let drafts = root.join("home").join("user").join("Drafts");
        assert_eq!(
            fx.mini.wire_path_from_absolute(&drafts).as_deref(),
            Some("home/user/Drafts")
        );
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let invalid = drafts.join(std::ffi::OsStr::from_bytes(b"\xff"));
            assert_eq!(fx.mini.wire_path_from_absolute(&invalid), None);
        }
    }

    #[test]
    fn wire_paths_reject_absolute_traversal_and_nul() {
        let fx = fixture();
        for bad in ["/etc/hosts", "../up", "a/../../b", "a\0b"] {
            assert!(
                fx.mini.read(bad).is_err(),
                "read must refuse wire path {bad:?}"
            );
            assert!(
                fx.mini.remove_safe(bad).is_err(),
                "remove must refuse wire path {bad:?}"
            );
        }
        // An absolute path is refused outright, never re-rooted: the same
        // string without the slash resolves fine.
        stdfs::write(fx.root.join("etc-hosts"), "x").unwrap();
        assert!(fx.mini.read("etc-hosts").is_ok());
        assert!(matches!(
            fx.mini.read("/etc-hosts"),
            Err(ChanError::PathEscape)
        ));
    }

    #[test]
    fn root_and_home_are_protected_from_delete_and_move() {
        let fx = fixture();
        assert!(matches!(
            fx.mini.remove_safe("home/user"),
            Err(ChanError::ProtectedPath(_))
        ));
        assert!(matches!(
            fx.mini.move_plain("home/user", "home/user2"),
            Err(ChanError::ProtectedPath(_))
        ));
        assert!(fx.mini.remove_safe("").is_err());
    }

    /// A guard keyed on the canonical path must not be dodged by respelling
    /// it: the operation would still resolve to the protected directory, so
    /// every alternate spelling has to hit the same refusal.
    #[test]
    fn protection_survives_alternate_spellings_of_the_start_directory() {
        let fx = fixture();
        for spelling in [
            "home/user/",
            "home/./user",
            "home//user",
            "./home/user",
            "home/user/.",
        ] {
            assert!(
                matches!(
                    fx.mini.remove_safe(spelling),
                    Err(ChanError::ProtectedPath(_))
                ),
                "remove_safe must refuse the start directory spelled {spelling:?}"
            );
            assert!(
                matches!(
                    fx.mini.move_plain(spelling, "moved"),
                    Err(ChanError::ProtectedPath(_))
                ),
                "move_plain must refuse the start directory spelled {spelling:?}"
            );
            assert!(
                matches!(
                    fx.mini.copy_plain(spelling, "copied"),
                    Err(ChanError::ProtectedPath(_))
                ),
                "copy_plain must refuse the start directory spelled {spelling:?}"
            );
        }
        assert!(
            fx.root.join("home/user").is_dir(),
            "no spelling may have moved or removed the start directory"
        );
    }

    /// The same normalization keeps ordinary paths addressable under any
    /// spelling instead of erroring or resolving somewhere else.
    #[test]
    fn alternate_spellings_address_the_same_ordinary_path() {
        let fx = fixture();
        stdfs::write(fx.root.join("home/user/note.md"), "body").unwrap();
        for spelling in [
            "home/user/note.md",
            "home/./user/note.md",
            "home//user/note.md",
            "./home/user/note.md",
        ] {
            assert_eq!(
                fx.mini.read_text_with_stat(spelling).unwrap().0,
                "body",
                "spelling {spelling:?} must read the same file"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_inert_everywhere() {
        let fx = fixture();
        stdfs::write(fx.root.join("real.txt"), "content").unwrap();
        std::os::unix::fs::symlink(fx.root.join("real.txt"), fx.root.join("link.txt")).unwrap();
        std::os::unix::fs::symlink(fx.root.join("home"), fx.root.join("homelink")).unwrap();

        // Visible in listings, marked by classify, refused by every op.
        let names: Vec<String> = fx
            .mini
            .list("")
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(names.contains(&"link.txt".to_string()));
        assert_eq!(
            fx.mini.classify("link.txt").unwrap().kind,
            fs_ops::PathKind::Symlink
        );
        assert!(fx.mini.read("link.txt").is_err());
        assert!(fx.mini.write_text("link.txt", "x").is_err());
        assert!(fx.mini.remove_safe("link.txt").is_err());
        assert!(fx.mini.move_plain("link.txt", "moved.txt").is_err());
        assert!(fx.mini.copy_plain("link.txt", "copied.txt").is_err());
        // A directory symlink is not a valid terminal start directory.
        assert!(fx.mini.resolve_directory("homelink").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn special_nodes_are_omitted_and_refused() {
        let fx = fixture();
        let status = std::process::Command::new("mkfifo")
            .arg(fx.root.join("pipe"))
            .status()
            .expect("mkfifo");
        assert!(status.success());
        let names: Vec<String> = fx
            .mini
            .list("")
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(!names.contains(&"pipe".to_string()), "FIFOs never list");
        assert!(fx.mini.read("pipe").is_err(), "a FIFO read is refused");
        assert!(fx.mini.remove_safe("pipe").is_err());
    }

    /// Not macOS: APFS validates filenames as UTF-8 and rejects this one
    /// at creation with EILSEQ, so the fixture cannot be built there. The
    /// listing code under test is platform-neutral, and an entry it could
    /// alias cannot exist on an APFS volume in the first place.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn non_utf8_entries_are_skipped_not_aliased() {
        use std::os::unix::ffi::OsStrExt as _;
        let fx = fixture();
        let bad = std::ffi::OsStr::from_bytes(b"bad-\xff-name");
        stdfs::write(fx.root.join(bad), "x").unwrap();
        stdfs::write(fx.root.join("good.txt"), "x").unwrap();
        let names: Vec<String> = fx
            .mini
            .list("")
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(names.contains(&"good.txt".to_string()));
        assert!(
            !names.iter().any(|n| n.contains("bad-")),
            "a non-UTF-8 name must not appear under a lossy alias: {names:?}"
        );
    }

    #[test]
    fn listing_shows_dotfiles_and_control_dirs() {
        let fx = fixture();
        stdfs::create_dir(fx.root.join(".git")).unwrap();
        stdfs::create_dir(fx.root.join(".chan")).unwrap();
        stdfs::write(fx.root.join(".zshrc"), "export A=1").unwrap();
        let names: Vec<String> = fx
            .mini
            .list("")
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        for expected in [".git", ".chan", ".zshrc"] {
            assert!(names.contains(&expected.to_string()), "missing {expected}");
        }
    }

    #[test]
    fn extensionless_text_sniffs_and_binary_refuses() {
        let fx = fixture();
        stdfs::write(fx.root.join("Kconfig"), "config FOO\n\tbool\n").unwrap();
        stdfs::write(fx.root.join("blob.bin"), [0u8, 159, 146, 150]).unwrap();
        assert!(fx.mini.sniff_is_text("Kconfig"));
        assert!(fx.mini.read_text_with_stat("Kconfig").is_ok());
        assert!(!fx.mini.sniff_is_text("blob.bin"));
        assert!(fx.mini.read_text_with_stat("blob.bin").is_err());
    }

    #[test]
    fn streamed_read_emits_meta_chunks_done() {
        let fx = fixture();
        stdfs::write(fx.root.join("note.md"), "hello world").unwrap();
        let mut saw_meta = false;
        let mut body = String::new();
        let mut saw_done = false;
        fx.mini
            .read_text_with_stat_chunked("note.md", 4, |event| {
                match event {
                    TextReadEvent::Meta(stat) => {
                        assert_eq!(stat.size, 11);
                        saw_meta = true;
                    }
                    TextReadEvent::Chunk(chunk) => body.push_str(chunk),
                    TextReadEvent::Done => saw_done = true,
                }
                true
            })
            .unwrap();
        assert!(saw_meta && saw_done);
        assert_eq!(body, "hello world");
    }

    #[test]
    fn cas_write_succeeds_fresh_and_conflicts_stale() {
        let fx = fixture();
        stdfs::write(fx.root.join("note.md"), "v1").unwrap();
        let (_, stat) = fx.mini.read_text_with_stat("note.md").unwrap();
        fx.mini
            .write_text_if_unchanged("note.md", stat.mtime_ns, Some("v1"), "v2")
            .unwrap();
        // The stale token now conflicts and reports the current one.
        let conflict = fx
            .mini
            .write_text_if_unchanged("note.md", stat.mtime_ns, Some("v1"), "v3");
        assert!(matches!(conflict, Err(ChanError::WriteConflict { .. })));
        assert_eq!(fx.mini.read_text_with_stat("note.md").unwrap().0, "v2");
    }

    #[test]
    fn create_refuses_existing_paths() {
        let fx = fixture();
        fx.mini.create_file("new.md", "x").unwrap();
        assert!(matches!(
            fx.mini.create_file("new.md", "y"),
            Err(ChanError::PathAlreadyExists(_))
        ));
        fx.mini.create_dir("fresh").unwrap();
        assert!(matches!(
            fx.mini.create_dir("fresh"),
            Err(ChanError::PathAlreadyExists(_))
        ));
    }

    #[test]
    fn remove_safe_covers_files_and_empty_dirs_only() {
        let fx = fixture();
        stdfs::write(fx.root.join("gone.txt"), "x").unwrap();
        fx.mini.remove_safe("gone.txt").unwrap();
        assert!(!fx.root.join("gone.txt").exists());

        stdfs::create_dir(fx.root.join("empty")).unwrap();
        fx.mini.remove_safe("empty").unwrap();
        assert!(!fx.root.join("empty").exists());

        stdfs::create_dir(fx.root.join("full")).unwrap();
        stdfs::write(fx.root.join("full/inner.txt"), "x").unwrap();
        assert!(matches!(
            fx.mini.remove_safe("full"),
            Err(ChanError::DirectoryNotEmpty(path)) if path == "full"
        ));
        assert!(fx.root.join("full/inner.txt").exists(), "nothing mutated");
    }

    #[test]
    fn move_plain_renames_without_clobbering() {
        let fx = fixture();
        stdfs::write(fx.root.join("a.txt"), "a").unwrap();
        stdfs::write(fx.root.join("b.txt"), "b").unwrap();
        fx.mini.move_plain("a.txt", "moved/a.txt").unwrap();
        assert_eq!(
            stdfs::read_to_string(fx.root.join("moved/a.txt")).unwrap(),
            "a"
        );
        assert!(matches!(
            fx.mini.move_plain("moved/a.txt", "b.txt"),
            Err(ChanError::PathAlreadyExists(_))
        ));
        assert_eq!(stdfs::read_to_string(fx.root.join("b.txt")).unwrap(), "b");
    }

    fn temp_leftovers(fx: &Fixture) -> Vec<String> {
        fx.mini
            .list("")
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .filter(|n| n.contains("chan-copy"))
            .collect()
    }

    #[test]
    fn move_plain_refuses_a_file_created_inside_the_race_window() {
        let fx = fixture();
        stdfs::write(fx.root.join("mine.txt"), "mine").unwrap();
        let theirs = fx.root.join("taken.txt");
        race_window::set(move || stdfs::write(theirs, "theirs").unwrap());

        let result = fx.mini.move_plain("mine.txt", "taken.txt");

        assert!(
            matches!(result, Err(ChanError::PathAlreadyExists(ref path)) if path == "taken.txt"),
            "a destination created after the check must be a conflict: {result:?}"
        );
        assert_eq!(
            stdfs::read_to_string(fx.root.join("taken.txt")).unwrap(),
            "theirs",
            "the file created inside the window survives"
        );
        assert_eq!(
            stdfs::read_to_string(fx.root.join("mine.txt")).unwrap(),
            "mine",
            "the source stays where it was"
        );
    }

    #[test]
    fn move_plain_refuses_an_empty_directory_created_inside_the_race_window() {
        let fx = fixture();
        stdfs::create_dir(fx.root.join("src")).unwrap();
        stdfs::write(fx.root.join("src/inner.txt"), "inner").unwrap();
        let theirs = fx.root.join("dst");
        // POSIX rename(2) replaces an empty destination directory, so this
        // is the directory form of the same clobber.
        race_window::set(move || stdfs::create_dir(theirs).unwrap());

        let result = fx.mini.move_plain("src", "dst");

        assert!(
            matches!(result, Err(ChanError::PathAlreadyExists(ref path)) if path == "dst"),
            "{result:?}"
        );
        assert!(fx.root.join("src/inner.txt").exists(), "source intact");
        assert!(!fx.root.join("dst/inner.txt").exists(), "nothing moved in");
    }

    #[test]
    fn copy_plain_refuses_a_file_created_inside_the_race_window() {
        let fx = fixture();
        stdfs::write(fx.root.join("mine.txt"), "mine").unwrap();
        let theirs = fx.root.join("taken.txt");
        race_window::set(move || stdfs::write(theirs, "theirs").unwrap());

        let result = fx.mini.copy_plain("mine.txt", "taken.txt");

        assert!(
            matches!(result, Err(ChanError::PathAlreadyExists(ref path)) if path == "taken.txt"),
            "{result:?}"
        );
        assert_eq!(
            stdfs::read_to_string(fx.root.join("taken.txt")).unwrap(),
            "theirs"
        );
        assert!(temp_leftovers(&fx).is_empty(), "the staged copy is removed");
    }

    /// The atomic writer decides whether to validate UTF-8 from the path it
    /// writes, so a single-file copy must write under a name that classifies
    /// like its destination.
    #[test]
    fn copy_plain_to_a_markdown_name_refuses_non_utf8_bytes() {
        let fx = fixture();
        stdfs::write(fx.root.join("blob.bin"), b"\xff\xfe not text").unwrap();
        stdfs::write(fx.root.join("plain.bin"), "text").unwrap();

        let refused = fx.mini.copy_plain("blob.bin", "note.md");
        eprintln!(
            "copy_plain={refused:?}; note.md exists={}",
            fx.root.join("note.md").exists()
        );

        assert!(
            matches!(refused, Err(ChanError::NonUtf8EditableText(_))),
            "a markdown destination must refuse non-UTF-8 bytes: {refused:?}"
        );
        assert!(!fx.root.join("note.md").exists());
        fx.mini.copy_plain("plain.bin", "copied.md").unwrap();
        assert_eq!(
            stdfs::read_to_string(fx.root.join("copied.md")).unwrap(),
            "text"
        );
        assert!(temp_leftovers(&fx).is_empty(), "no copy stage remains");
    }

    #[test]
    fn copy_plain_names_the_destination_in_a_utf8_refusal() {
        let fx = fixture();
        stdfs::write(fx.root.join("blob.bin"), b"\xff\xfe not text").unwrap();

        let refused = fx.mini.copy_plain("blob.bin", "note.md");

        assert!(
            matches!(&refused, Err(ChanError::NonUtf8EditableText(message))
                if message.ends_with(": note.md") && !message.contains("chan-copy")),
            "the refusal names the destination, not the stage: {refused:?}"
        );
    }

    #[test]
    fn cross_device_move_refuses_a_file_created_inside_the_race_window() {
        let fx = fixture();
        stdfs::write(fx.root.join("mine.txt"), "mine").unwrap();
        let theirs = fx.root.join("taken.txt");
        race_window::set(move || stdfs::write(theirs, "theirs").unwrap());

        let result = fx.mini.move_across_devices("mine.txt", "taken.txt");

        assert!(
            matches!(result, Err(ChanError::PathAlreadyExists(ref path)) if path == "taken.txt"),
            "{result:?}"
        );
        assert_eq!(
            stdfs::read_to_string(fx.root.join("taken.txt")).unwrap(),
            "theirs"
        );
        assert_eq!(
            stdfs::read_to_string(fx.root.join("mine.txt")).unwrap(),
            "mine",
            "a refused cross-device move keeps its source"
        );
        assert!(temp_leftovers(&fx).is_empty(), "the staged copy is removed");
    }

    #[test]
    fn cross_device_fallback_copies_then_removes_source() {
        let fx = fixture();
        stdfs::create_dir_all(fx.root.join("src/sub")).unwrap();
        stdfs::write(fx.root.join("src/one.txt"), "1").unwrap();
        stdfs::write(fx.root.join("src/sub/two.txt"), "2").unwrap();
        // Exercise the fallback lane directly: EXDEV itself needs two
        // filesystems, but everything after the errno branch is shared.
        fx.mini.move_across_devices("src", "dst").unwrap();
        assert!(!fx.root.join("src").exists(), "source removed last");
        assert_eq!(
            stdfs::read_to_string(fx.root.join("dst/sub/two.txt")).unwrap(),
            "2"
        );
        let leftovers: Vec<String> = fx
            .mini
            .list("")
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .filter(|n| n.contains("chan-copy"))
            .collect();
        assert!(leftovers.is_empty(), "no temp trees remain: {leftovers:?}");
    }

    /// Every file below `dir` with its bytes, by path relative to `dir`.
    fn files_below(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(folder) = pending.pop() {
            for entry in stdfs::read_dir(&folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let rel = fs_ops::rel_path_text(path.strip_prefix(dir).unwrap());
                    out.push((rel, stdfs::read(&path).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn files_below_uses_slashes_between_components() {
        let fx = fixture();
        stdfs::write(fx.root.join("home/user/note.md"), "text").unwrap();
        assert_eq!(
            files_below(&fx.root),
            [("home/user/note.md".to_string(), b"text".to_vec())]
        );
    }

    #[test]
    fn a_listing_omits_the_trash_hidden_name() {
        let fx = fixture();
        stdfs::create_dir_all(fx.root.join("dir/.chan-trash-del-1")).unwrap();
        stdfs::write(fx.root.join("dir/.chan-trash-del-1/inner.txt"), "moving").unwrap();
        stdfs::write(fx.root.join("dir/.chan-trash-del-2"), "moving").unwrap();
        stdfs::write(fx.root.join("dir/.chan-trash-delx"), "user").unwrap();
        stdfs::write(fx.root.join("dir/chan-trash-del-1"), "user").unwrap();
        let mut names: Vec<String> = fx
            .mini
            .list("dir")
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        names.sort();
        assert_eq!(names, [".chan-trash-delx", "chan-trash-del-1"]);
    }

    /// A plain copy leaves out both reserved prefixes, the trash's hidden
    /// name as a folder and as a file and a write temporary alike.
    #[test]
    fn plain_directory_copy_omits_the_trash_hidden_name() {
        let fx = fixture();
        stdfs::create_dir_all(fx.root.join("source/.chan-trash-del-1")).unwrap();
        stdfs::write(fx.root.join("source/.chan-trash-del-1/inner.txt"), "moving").unwrap();
        stdfs::write(fx.root.join("source/.chan-trash-del-2"), "moving").unwrap();
        stdfs::write(fx.root.join("source/.chan-write-leftover"), "half").unwrap();
        stdfs::write(fx.root.join("source/.chan-trash-delx"), "user").unwrap();

        fx.mini.copy_plain("source", "target").unwrap();

        assert_eq!(
            files_below(&fx.root.join("target")),
            [(".chan-trash-delx".to_string(), b"user".to_vec())]
        );
        assert_eq!(stdfs::read_dir(fx.root.join("target")).unwrap().count(), 1);
    }

    /// The cross-device fallback copies without reserved names and then
    /// removes the source tree, so a tree holding a folder or file a
    /// workspace is moving to the trash is refused, naming that entry,
    /// before anything is copied: every byte of the source stays, the
    /// hidden entry included, and nothing is made beside the destination.
    #[test]
    fn cross_device_move_refuses_a_tree_holding_the_trash_hidden_name() {
        for (hidden, is_dir) in [
            ("src/.chan-trash-del-1", true),
            ("src/sub/deeper/.chan-trash-del-2", false),
            ("src/.chan-write-stage/.chan-trash-del-3", true),
        ] {
            let fx = fixture();
            stdfs::create_dir_all(fx.root.join("src/sub/deeper")).unwrap();
            stdfs::write(fx.root.join("src/one.txt"), "1").unwrap();
            stdfs::write(fx.root.join("src/sub/two.txt"), "2").unwrap();
            let hidden_path = fx.root.join(hidden);
            if is_dir {
                stdfs::create_dir_all(&hidden_path).unwrap();
                stdfs::write(hidden_path.join("payload.txt"), "only copy").unwrap();
            } else {
                stdfs::create_dir_all(hidden_path.parent().unwrap()).unwrap();
                stdfs::write(&hidden_path, "only copy").unwrap();
            }
            let before = files_below(&fx.root.join("src"));
            let root_names = || {
                let mut names: Vec<_> = stdfs::read_dir(&fx.root)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect();
                names.sort();
                names
            };
            let root_before = root_names();

            let result = fx.mini.move_across_devices("src", "dst");

            assert!(
                matches!(&result, Err(ChanError::ProtectedPath(path)) if path == hidden),
                "{hidden}: {result:?}"
            );
            assert_eq!(files_below(&fx.root.join("src")), before, "{hidden}");
            assert_eq!(root_names(), root_before, "{hidden}: nothing made");
        }
    }

    /// A cross-device move removes from the source only what it copied, as
    /// it was copied: a hidden trash name made in the source while the copy
    /// ran, the only copy of a delete in flight, stays there, and so do a
    /// file that arrived and a file that changed meanwhile, with the folders
    /// that hold them; the move says both trees remain.
    #[test]
    fn a_cross_device_move_keeps_what_arrived_or_changed_during_the_copy() {
        let fx = fixture();
        stdfs::create_dir_all(fx.root.join("src/sub")).unwrap();
        stdfs::write(fx.root.join("src/one.txt"), "1").unwrap();
        stdfs::write(fx.root.join("src/sub/two.txt"), "2").unwrap();
        stdfs::write(fx.root.join("src/sub/three.txt"), "3").unwrap();
        let hidden = fx.root.join("src/.chan-trash-del-123");
        let late = fx.root.join("src/sub/late.txt");
        let changed = fx.root.join("src/one.txt");
        race_window::set({
            let (hidden, late, changed) = (hidden.clone(), late.clone(), changed.clone());
            move || {
                stdfs::write(hidden, "only copy").unwrap();
                stdfs::write(late, "late").unwrap();
                stdfs::write(changed, "1, changed").unwrap();
            }
        });

        let result = fx.mini.move_across_devices("src", "dst");

        assert!(
            matches!(&result, Err(ChanError::Io(message))
                if message.contains("both source and destination remain")),
            "{result:?}"
        );
        assert_eq!(stdfs::read_to_string(&hidden).unwrap(), "only copy");
        assert_eq!(stdfs::read_to_string(&late).unwrap(), "late");
        assert_eq!(stdfs::read_to_string(&changed).unwrap(), "1, changed");
        assert!(!fx.root.join("src/sub/two.txt").exists());
        assert!(!fx.root.join("src/sub/three.txt").exists());
        assert_eq!(
            files_below(&fx.root.join("dst")),
            [
                ("one.txt".to_string(), b"1".to_vec()),
                ("sub/three.txt".to_string(), b"3".to_vec()),
                ("sub/two.txt".to_string(), b"2".to_vec()),
            ]
        );
    }

    /// Write temporaries in a moved tree are still left out of the copy and
    /// go with the source, as before.
    #[test]
    fn cross_device_move_still_drops_write_temporaries() {
        let fx = fixture();
        stdfs::create_dir_all(fx.root.join("src/.chan-write-stage")).unwrap();
        stdfs::write(fx.root.join("src/.chan-write-stage/partial.bin"), "half").unwrap();
        stdfs::write(fx.root.join("src/.chan-write-leftover"), "half").unwrap();
        stdfs::write(fx.root.join("src/one.txt"), "1").unwrap();

        fx.mini.move_across_devices("src", "dst").unwrap();

        assert!(!fx.root.join("src").exists(), "source removed");
        assert_eq!(
            files_below(&fx.root.join("dst")),
            [("one.txt".to_string(), b"1".to_vec())]
        );
    }

    #[test]
    fn copy_plain_refuses_above_transfer_cap_without_partial_destination() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_path_buf();
        stdfs::create_dir_all(root.join("home/user")).unwrap();
        let start = root.join("home/user");
        let cap = 4096;
        let mini = MiniWorkspace::open(&root, &start, cap).expect("open");
        stdfs::File::create(root.join("huge.bin"))
            .unwrap()
            .set_len(cap + 1)
            .unwrap();

        let error = mini.copy_plain("huge.bin", "copy.bin").unwrap_err();

        assert!(
            matches!(
                error,
                ChanError::WriteTooLarge {
                    kind: "bytes",
                    size,
                    limit,
                } if size == cap + 1 && limit == cap
            ),
            "{error:?}"
        );
        assert!(!root.join("copy.bin").exists(), "no destination");
        // Read the directory itself: listings hide the writer's temporaries.
        let mut names: Vec<String> = stdfs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["home".to_string(), "huge.bin".to_string()],
            "a rejected copy must leave no temp sibling"
        );
    }

    #[test]
    fn copy_plain_preflights_and_cleans_temp_on_failure() {
        let fx = fixture();
        stdfs::create_dir_all(fx.root.join("tree/sub")).unwrap();
        stdfs::write(fx.root.join("tree/f.txt"), "f").unwrap();
        fx.mini.copy_plain("tree", "tree2").unwrap();
        assert!(fx.root.join("tree2/f.txt").exists());
        assert!(fx.root.join("tree/f.txt").exists(), "copy keeps the source");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(fx.root.join("tree/f.txt"), fx.root.join("tree/l.txt"))
                .unwrap();
            assert!(
                fx.mini.copy_plain("tree", "tree3").is_err(),
                "a symlink anywhere in the source tree fails the preflight"
            );
            assert!(!fx.root.join("tree3").exists(), "no partial destination");
            let leftovers: Vec<String> = fx
                .mini
                .list("")
                .unwrap()
                .into_iter()
                .map(|e| e.name)
                .filter(|n| n.contains("chan-copy"))
                .collect();
            assert!(leftovers.is_empty(), "temp cleaned: {leftovers:?}");
        }
    }

    #[test]
    fn a_destination_inside_the_source_is_refused_on_every_tree_lane() {
        let fx = fixture();
        stdfs::create_dir_all(fx.root.join("proj/sub")).unwrap();
        stdfs::write(fx.root.join("proj/f.txt"), "f").unwrap();

        // The File Browser's own paste-into-itself: copy `proj`, enter it,
        // paste. Without the guard the destination is created first and then
        // read back as one of the source's entries, and the walk never ends.
        assert!(matches!(
            fx.mini.copy_plain("proj", "proj/proj"),
            Err(ChanError::DestinationInsideSource(path)) if path == "proj/proj"
        ));
        assert!(matches!(
            fx.mini.copy_plain("proj", "proj/sub/deep"),
            Err(ChanError::DestinationInsideSource(_))
        ));
        assert!(matches!(
            fx.mini.move_plain("proj", "proj/sub/deep"),
            Err(ChanError::DestinationInsideSource(_))
        ));
        // The cross-device lane carries the same recursion and never reaches
        // the rename that would have refused it with EINVAL.
        assert!(matches!(
            fx.mini.move_across_devices("proj", "proj/proj"),
            Err(ChanError::DestinationInsideSource(_))
        ));
        // A move onto itself is not this rule's case: it terminates on its
        // own, and the already-exists refusal names it more accurately.
        assert!(matches!(
            fx.mini.move_plain("proj", "proj"),
            Err(ChanError::PathAlreadyExists(_))
        ));

        // Nothing was mutated, and a sibling whose name merely shares the
        // source's prefix is not a descendant.
        assert!(fx.mini.list("proj").unwrap().len() == 2, "source intact");
        fx.mini.copy_plain("proj", "projector").unwrap();
        assert!(fx.root.join("projector/f.txt").exists());
    }

    #[test]
    fn copy_plain_refuses_an_existing_destination_inside_the_source_as_containment() {
        let fx = fixture();
        stdfs::create_dir_all(fx.root.join("proj/sub")).unwrap();
        stdfs::write(fx.root.join("proj/f.txt"), "f").unwrap();
        // Containment is decided before the no-clobber check, so a
        // destination that both sits inside the source and already exists
        // is refused as containment rather than as a collision.
        assert!(matches!(
            fx.mini.copy_plain("proj", "proj/sub"),
            Err(ChanError::DestinationInsideSource(path)) if path == "proj/sub"
        ));
        assert_eq!(fx.mini.list("proj").unwrap().len(), 2, "source intact");
    }

    #[cfg(unix)]
    #[test]
    fn mutations_refuse_destination_through_symlink_alias() {
        for operation in [
            MiniWorkspace::move_plain,
            MiniWorkspace::copy_plain,
            MiniWorkspace::move_across_devices,
        ] {
            let fx = fixture();
            stdfs::create_dir_all(fx.root.join("a/sub")).unwrap();
            stdfs::write(fx.root.join("a/file.txt"), "source").unwrap();
            std::os::unix::fs::symlink("a/sub", fx.root.join("link")).unwrap();
            let result = operation(&fx.mini, "a", "link/x/y");
            let stray = fx.root.join("a/sub/x").exists();
            assert!(
                matches!(&result, Err(ChanError::DestinationInsideSource(_))) && !stray,
                "mutation={result:?}; stray source directory={stray}"
            );
            assert_eq!(stdfs::read_dir(fx.root.join("a/sub")).unwrap().count(), 0);
            assert_eq!(
                stdfs::read_to_string(fx.root.join("a/file.txt")).unwrap(),
                "source"
            );
        }
    }

    #[test]
    fn resolve_write_target_speaks_the_wire_dialect_and_allows_a_missing_leaf_only() {
        let fx = fixture();
        for bad in ["/etc/hosts", "../up", "a/../../b", "a\0b", ""] {
            assert!(
                fx.mini.resolve_write_target(bad).is_err(),
                "write target must refuse wire path {bad:?}"
            );
        }
        // A missing leaf is the normal promotion case: the promotion
        // creates it. Its parent is opened here, so it must exist.
        assert!(matches!(
            fx.mini.resolve_write_target("home/user/new-dir/note.md"),
            Err(ChanError::NotFound(_))
        ));
        stdfs::create_dir(fx.root.join("home/user/new-dir")).unwrap();
        let (rel, target) = fx
            .mini
            .resolve_write_target("home/user/new-dir/note.md")
            .unwrap();
        assert_eq!(rel, "home/user/new-dir/note.md");
        assert_eq!(
            target.abs(),
            fx.root
                .canonicalize()
                .unwrap()
                .join("home/user/new-dir/note.md")
        );
        // Alternate spellings resolve to the same canonical form.
        let (respelled, _) = fx
            .mini
            .resolve_write_target("home//user/./new-dir/note.md")
            .unwrap();
        assert_eq!(respelled, "home/user/new-dir/note.md");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_write_target_refuses_symlink_components_anywhere() {
        let fx = fixture();
        std::os::unix::fs::symlink(fx.root.join("home"), fx.root.join("homelink")).unwrap();
        stdfs::write(fx.root.join("real.txt"), "x").unwrap();
        std::os::unix::fs::symlink(fx.root.join("real.txt"), fx.root.join("link.txt")).unwrap();
        // A symlinked ancestor is refused even though the workspace
        // lane's canonical-root containment check would be vacuous over
        // a `/` root.
        assert!(matches!(
            fx.mini.resolve_write_target("homelink/user/note.md"),
            Err(ChanError::SpecialFile { .. })
        ));
        // A symlinked leaf is refused rather than judged by the
        // no-clobber rule: writing through it would follow the alias.
        assert!(matches!(
            fx.mini.resolve_write_target("link.txt"),
            Err(ChanError::SpecialFile { .. })
        ));
        // An existing REGULAR leaf resolves; the promotion's own
        // no-clobber semantics decide what happens to it.
        assert!(fx.mini.resolve_write_target("real.txt").is_ok());
    }

    /// Every entry below `dir`, by its `dir`-relative name, sorted.
    #[cfg(unix)]
    fn names_below(dir: &Path) -> Vec<String> {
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

    /// A standalone draft store under the fixture's home, holding the
    /// single-file draft `untitled`.
    #[cfg(unix)]
    fn store_with_a_draft(fx: &Fixture) -> crate::draft_store::DraftStore {
        let store = crate::draft_store::DraftStore::open(&fx.root.join("home/user/.chan")).unwrap();
        store.create_draft("untitled", "draft.md", "mine").unwrap();
        store
    }

    /// `home/user/notes/` is renamed and a symbolic link to a directory
    /// outside the root takes its name after the facade resolved the target
    /// and before the promotion stages anything. The promotion works in the
    /// directory the facade resolved, so nothing reaches the outside
    /// directory at any point, and the facade's last resolution of the
    /// parent leaves the root: the promotion is refused and the draft is
    /// kept.
    #[cfg(unix)]
    #[test]
    fn draft_promotion_writes_nothing_outside_the_root_when_an_ancestor_becomes_an_outbound_link_before_staging(
    ) {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        let fx = fixture();
        stdfs::create_dir_all(fx.root.join("home/user/notes/sub")).unwrap();
        let outside = tempfile::tempdir().unwrap();
        stdfs::create_dir(outside.path().join("sub")).unwrap();
        let store = store_with_a_draft(&fx);
        let (rel, target) = fx
            .mini
            .resolve_write_target("home/user/notes/sub/note.md")
            .unwrap();
        let swapped = Rc::new(Cell::new(false));
        crate::drafts::steps::at(crate::drafts::steps::Step::Resolved, {
            let notes = fx.root.join("home/user/notes");
            let old = fx.root.join("home/user/notes-old");
            let (outside, swapped) = (outside.path().to_path_buf(), Rc::clone(&swapped));
            move || {
                swapped.set(true);
                stdfs::rename(&notes, old)?;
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

        let result = store.promote_to("untitled", &target, &rel);

        assert!(swapped.get(), "the other writer never acted");
        let seen = seen.borrow();
        assert!(
            seen.len() == 2 && seen.iter().all(|names| names == &["sub"]),
            "the outside directory held {seen:?}"
        );
        assert_eq!(names_below(outside.path()), ["sub"]);
        let draft = store.drafts_dir().join("untitled");
        assert!(draft.is_dir(), "the draft was retired");
        assert_eq!(names_below(&draft), ["draft.md"]);
        assert!(
            matches!(result, Err(ChanError::WriteConflict { .. })),
            "{result:?}"
        );
        assert_eq!(names_below(&fx.root.join("home/user/notes-old")), ["sub"]);
    }

    /// `home/user/notes/` is moved out of the root after the publication
    /// and a symbolic link to it takes its name: the parent's path still
    /// reaches the directory the promotion worked in, but only by leaving
    /// the root. The facade's last resolution refuses it, what was placed is
    /// taken back, and the draft is kept.
    #[cfg(unix)]
    #[test]
    fn draft_promotion_keeps_the_draft_when_an_ancestor_moves_outside_the_root_behind_a_link_before_its_last_check(
    ) {
        use std::cell::Cell;
        use std::rc::Rc;

        let fx = fixture();
        stdfs::create_dir_all(fx.root.join("home/user/notes/sub")).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let store = store_with_a_draft(&fx);
        let (rel, target) = fx
            .mini
            .resolve_write_target("home/user/notes/sub/note.md")
            .unwrap();
        let swapped = Rc::new(Cell::new(false));
        crate::no_replace::hooks::at(crate::no_replace::hooks::Point::Promoted, {
            let notes = fx.root.join("home/user/notes");
            let moved = outside.path().join("notes");
            let swapped = Rc::clone(&swapped);
            move || {
                swapped.set(true);
                stdfs::rename(&notes, &moved)?;
                std::os::unix::fs::symlink(moved, notes)
            }
        });

        let result = store.promote_to("untitled", &target, &rel);

        assert!(swapped.get(), "the other writer never acted");
        let draft = store.drafts_dir().join("untitled");
        assert!(draft.is_dir(), "the draft was retired");
        assert_eq!(names_below(&draft), ["draft.md"]);
        assert!(
            matches!(result, Err(ChanError::WriteConflict { .. })),
            "{result:?}"
        );
        assert_eq!(names_below(outside.path()), ["notes", "notes/sub"]);
    }

    /// A facade over a root that is not `/`, whose root is renamed aside,
    /// with a new empty directory put at its path or nothing, before the
    /// facade resolves the target or after it did and before the promotion
    /// stages anything. The facade's handle still reaches the moved tree,
    /// but the root's path names another directory or nothing: either way
    /// the promotion is a write conflict, the moved tree holds nothing it
    /// made, nothing reaches the root's path, and the draft is kept.
    #[cfg(unix)]
    #[test]
    fn draft_promotion_keeps_the_draft_when_the_root_is_moved_or_replaced() {
        use std::cell::Cell;
        use std::rc::Rc;

        for replaced in [true, false] {
            for before_resolution in [true, false] {
                let case = format!("replaced {replaced}, before resolution {before_resolution}");
                let base = tempfile::tempdir().unwrap();
                let root = base.path().join("root");
                stdfs::create_dir_all(root.join("home/user/notes/sub")).unwrap();
                let mini = MiniWorkspace::open(&root, &root.join("home/user"), 1 << 20).unwrap();
                let store =
                    crate::draft_store::DraftStore::open(&base.path().join("state")).unwrap();
                store.create_draft("untitled", "draft.md", "mine").unwrap();
                let moved = base.path().join("moved");
                let swapped = Rc::new(Cell::new(false));
                let swap = {
                    let (root, moved, swapped) = (root.clone(), moved.clone(), Rc::clone(&swapped));
                    move || {
                        swapped.set(true);
                        stdfs::rename(&root, moved)?;
                        if replaced {
                            stdfs::create_dir(root)?;
                        }
                        Ok(())
                    }
                };
                if before_resolution {
                    swap().unwrap();
                } else {
                    crate::drafts::steps::at(crate::drafts::steps::Step::Resolved, swap);
                }

                let result = mini
                    .resolve_write_target("home/user/notes/sub/note.md")
                    .and_then(|(rel, target)| store.promote_to("untitled", &target, &rel));

                assert!(swapped.get(), "{case}: the other writer never acted");
                assert!(
                    matches!(result, Err(ChanError::WriteConflict { .. })),
                    "{case}: {result:?}"
                );
                let draft = store.drafts_dir().join("untitled");
                assert_eq!(names_below(&draft), ["draft.md"], "{case}: draft");
                assert_eq!(
                    stdfs::read_to_string(draft.join("draft.md")).unwrap(),
                    "mine",
                    "{case}: draft text"
                );
                assert_eq!(
                    names_below(&moved),
                    [
                        "home",
                        "home/user",
                        "home/user/notes",
                        "home/user/notes/sub"
                    ],
                    "{case}: moved root"
                );
                if replaced {
                    assert_eq!(names_below(&root), Vec::<String>::new(), "{case}: new root");
                } else {
                    assert!(!root.exists(), "{case}: something took the root's path");
                }
            }
        }
    }

    /// When another writer moves an ancestor of a promotion's target.
    #[cfg(unix)]
    #[derive(Clone, Copy, Debug)]
    enum LinkedAt {
        /// After the facade looked at each component, before it opens the
        /// target's parent.
        Checked,
        /// After the facade resolved the target, before anything is staged.
        Resolved,
        /// Once the promotion published, before its last check.
        Promoted,
    }

    /// `home/user/notes/` is moved to `home/user/elsewhere/notes`, inside
    /// the root, and a relative symbolic link to it takes its name at
    /// `when`, while a single-file draft is promoted to
    /// `home/user/notes/sub/note.md`. The facade opens each ancestor without
    /// following a link, so the link is refused where the parent is opened:
    /// at the resolution, which fails, or at the last check, a write
    /// conflict that takes back what was placed. Either way nothing the
    /// promotion made is left under the moved directory and the draft is
    /// kept.
    #[cfg(unix)]
    fn ancestor_linked_inside_the_root(when: LinkedAt) {
        use std::cell::Cell;
        use std::rc::Rc;

        let fx = fixture();
        stdfs::create_dir_all(fx.root.join("home/user/notes/sub")).unwrap();
        stdfs::create_dir(fx.root.join("home/user/elsewhere")).unwrap();
        let store = store_with_a_draft(&fx);
        let swapped = Rc::new(Cell::new(false));
        let swap = {
            let notes = fx.root.join("home/user/notes");
            let moved = fx.root.join("home/user/elsewhere/notes");
            let swapped = Rc::clone(&swapped);
            move || {
                swapped.set(true);
                stdfs::rename(&notes, moved)?;
                std::os::unix::fs::symlink("elsewhere/notes", notes)
            }
        };
        match when {
            LinkedAt::Checked => {
                crate::drafts::steps::at(crate::drafts::steps::Step::Checked, swap)
            }
            LinkedAt::Resolved => {
                crate::drafts::steps::at(crate::drafts::steps::Step::Resolved, swap)
            }
            LinkedAt::Promoted => {
                crate::no_replace::hooks::at(crate::no_replace::hooks::Point::Promoted, swap)
            }
        }

        let result = fx
            .mini
            .resolve_write_target("home/user/notes/sub/note.md")
            .and_then(|(rel, target)| store.promote_to("untitled", &target, &rel));

        assert!(swapped.get(), "{when:?}: the other writer never acted");
        match (when, &result) {
            (LinkedAt::Checked, Err(ChanError::Io(message)))
                if message.ends_with("home/user/notes/sub is not a directory") => {}
            (LinkedAt::Resolved | LinkedAt::Promoted, Err(ChanError::WriteConflict { .. })) => {}
            _ => panic!("{when:?}: {result:?}"),
        }
        let draft = store.drafts_dir().join("untitled");
        assert_eq!(names_below(&draft), ["draft.md"], "{when:?}: draft");
        assert_eq!(
            stdfs::read_to_string(draft.join("draft.md")).unwrap(),
            "mine"
        );
        assert_eq!(
            names_below(&fx.root.join("home/user/elsewhere/notes")),
            ["sub"],
            "{when:?}: moved directory"
        );
    }

    #[cfg(unix)]
    #[test]
    fn draft_promotion_refuses_an_ancestor_that_becomes_a_link_inside_the_root_before_its_parent_is_opened(
    ) {
        ancestor_linked_inside_the_root(LinkedAt::Checked);
    }

    #[cfg(unix)]
    #[test]
    fn draft_promotion_keeps_the_draft_when_an_ancestor_becomes_a_link_inside_the_root_before_staging(
    ) {
        ancestor_linked_inside_the_root(LinkedAt::Resolved);
    }

    #[cfg(unix)]
    #[test]
    fn draft_promotion_keeps_the_draft_when_an_ancestor_becomes_a_link_inside_the_root_before_its_last_check(
    ) {
        ancestor_linked_inside_the_root(LinkedAt::Promoted);
    }

    /// A facade over a root that is not `/`, with `shared/team/docs` as its
    /// start directory, and a separate draft store holding the single-file
    /// draft `untitled`. `shared` is the ancestor a test makes searchable
    /// but not listable; it is put back to `0755` when the fixture drops,
    /// before the temporary directory is removed, an assertion's unwind
    /// included.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    struct SearchOnly {
        shared: PathBuf,
        docs: PathBuf,
        mini: MiniWorkspace,
        store: crate::draft_store::DraftStore,
        _base: tempfile::TempDir,
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    impl SearchOnly {
        fn new() -> Self {
            let base = tempfile::tempdir().unwrap();
            let root = base.path().join("root");
            let docs = root.join("shared/team/docs");
            stdfs::create_dir_all(&docs).unwrap();
            let mini = MiniWorkspace::open(&root, &docs, 1 << 20).unwrap();
            let store = crate::draft_store::DraftStore::open(&base.path().join("state")).unwrap();
            store.create_draft("untitled", "draft.md", "mine").unwrap();
            Self {
                shared: root.join("shared"),
                docs,
                mini,
                store,
                _base: base,
            }
        }

        fn set_shared_mode(&self, mode: u32) -> std::io::Result<()> {
            use std::os::unix::fs::PermissionsExt as _;
            stdfs::set_permissions(&self.shared, stdfs::Permissions::from_mode(mode))
        }

        /// Whether this process lists `shared` at mode `0111`, as root or a
        /// holder of `CAP_DAC_OVERRIDE` does, so no case here can be made.
        /// Otherwise the listing is refused with `PermissionDenied`.
        fn lists_a_search_only_directory(&self) -> bool {
            self.set_shared_mode(0o111).unwrap();
            let listed = stdfs::read_dir(&self.shared);
            self.set_shared_mode(0o755).unwrap();
            match listed {
                Ok(_) => true,
                Err(error) => {
                    assert_eq!(
                        error.kind(),
                        std::io::ErrorKind::PermissionDenied,
                        "control: listing the search-only directory"
                    );
                    false
                }
            }
        }

        /// The promotion landed: the target holds the draft's text and the
        /// draft is retired.
        fn assert_promoted(&self) {
            assert_eq!(
                stdfs::read_to_string(self.docs.join("saved.md")).unwrap(),
                "mine"
            );
            assert!(
                !self.store.drafts_dir().join("untitled").exists(),
                "the draft was kept"
            );
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    impl Drop for SearchOnly {
        fn drop(&mut self) {
            let _ = self.set_shared_mode(0o755);
        }
    }

    /// `shared` may be searched but not listed (mode `0111`), as a directory
    /// above a home directory often is. A direct write into `docs` by path
    /// succeeds, so the facade resolves the target and the promotion lands:
    /// passing through an ancestor asks nothing of it but search.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    #[test]
    fn draft_promotion_passes_through_an_ancestor_it_may_search_but_not_list() {
        let fx = SearchOnly::new();
        if fx.lists_a_search_only_directory() {
            eprintln!("SKIPPED: this process lists a 0o111 directory");
            return;
        }
        fx.set_shared_mode(0o111).unwrap();
        stdfs::write(fx.docs.join("by-path.txt"), "x")
            .expect("control: a write by path through the search-only directory");

        let (rel, target) = fx
            .mini
            .resolve_write_target("shared/team/docs/saved.md")
            .unwrap_or_else(|error| panic!("resolution under a search-only ancestor: {error:?}"));
        let promoted = fx.store.promote_to("untitled", &target, &rel);

        assert!(
            promoted.is_ok(),
            "promotion under a search-only ancestor: {promoted:?}"
        );
        fx.assert_promoted();
    }

    /// `shared` becomes searchable but not listable once the promotion has
    /// published, so only the last check's reopen of the target's parent
    /// walks through it; that reopen passes through and the promotion lands.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    #[test]
    fn draft_promotion_last_check_passes_through_an_ancestor_it_may_search_but_not_list() {
        use std::cell::Cell;
        use std::rc::Rc;

        let fx = SearchOnly::new();
        if fx.lists_a_search_only_directory() {
            eprintln!("SKIPPED: this process lists a 0o111 directory");
            return;
        }
        let (rel, target) = fx
            .mini
            .resolve_write_target("shared/team/docs/saved.md")
            .unwrap();
        let fired = Rc::new(Cell::new(false));
        crate::no_replace::hooks::at(crate::no_replace::hooks::Point::Promoted, {
            let fired = Rc::clone(&fired);
            let shared = fx.shared.clone();
            move || {
                use std::os::unix::fs::PermissionsExt as _;
                fired.set(true);
                stdfs::set_permissions(shared, stdfs::Permissions::from_mode(0o111))
            }
        });

        let promoted = fx.store.promote_to("untitled", &target, &rel);

        assert!(fired.get(), "the mode never changed");
        assert!(
            promoted.is_ok(),
            "last check under a search-only ancestor: {promoted:?}"
        );
        fx.assert_promoted();
    }

    #[test]
    fn resolve_free_name_appends_copy_suffixes() {
        let fx = fixture();
        stdfs::write(fx.root.join("doc.md"), "x").unwrap();
        let free = fx.mini.resolve_free_name("", "doc.md").unwrap();
        assert_eq!(free, "doc copy.md");
    }

    #[test]
    fn resolve_directory_requires_a_real_directory() {
        let fx = fixture();
        assert_eq!(
            fx.mini.resolve_directory("home/user").unwrap(),
            fx.root.canonicalize().unwrap().join("home/user")
        );
        assert!(fx.mini.resolve_directory("absent").is_err());
        stdfs::write(fx.root.join("f.txt"), "x").unwrap();
        assert!(fx.mini.resolve_directory("f.txt").is_err());
        // The root itself resolves for parent navigation.
        assert_eq!(
            fx.mini.resolve_directory("").unwrap(),
            fx.root.canonicalize().unwrap()
        );
    }

    #[test]
    fn root_queries_work_through_the_wire_dialect() {
        let fx = fixture();
        assert!(fx.mini.stat("").unwrap().is_dir);
        assert_eq!(
            fx.mini.classify("").unwrap().kind,
            fs_ops::PathKind::Directory
        );
        let names: Vec<String> = fx
            .mini
            .list(".")
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(names.contains(&"home".to_string()));
    }

    #[test]
    fn create_dir_makes_only_a_free_leaf() {
        let fx = fixture();
        stdfs::write(fx.root.join("file"), "theirs").unwrap();
        stdfs::create_dir(fx.root.join("dir")).unwrap();

        for rel in ["file", "dir"] {
            let result = fx.mini.create_dir(rel);
            assert!(
                matches!(&result, Err(ChanError::PathAlreadyExists(path)) if path == rel),
                "{rel}: {result:?}"
            );
        }
        let through_file = fx.mini.create_dir("file/sub");
        assert!(
            through_file.is_err() && !matches!(through_file, Err(ChanError::PathAlreadyExists(_))),
            "{through_file:?}"
        );
        let late = fx.root.join("late");
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _hook = crate::judged_publish_hooks::set(&fx.mini.root().join("late"), {
            let late = late.clone();
            let fired = std::sync::Arc::clone(&fired);
            move || {
                fired.store(true, std::sync::atomic::Ordering::SeqCst);
                stdfs::create_dir(&late).expect("make directory");
                stdfs::write(late.join("inner"), "theirs").expect("write inner");
            }
        });
        let raced = fx.mini.create_dir("late");
        fx.mini.create_dir("a/b/c").unwrap();

        assert!(fired.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            matches!(&raced, Err(ChanError::PathAlreadyExists(path)) if path == "late"),
            "{raced:?}"
        );
        assert_eq!(stdfs::read_to_string(late.join("inner")).unwrap(), "theirs");
        assert!(fx.root.join("a/b/c").is_dir());
        assert_eq!(
            stdfs::read_to_string(fx.root.join("file")).unwrap(),
            "theirs"
        );
    }

    #[test]
    fn streamed_creates_and_judged_replaces_go_through_the_wire_dialect() {
        let fx = fixture();
        fx.mini
            .create_atomic_stream("new.bin", AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"first")
            })
            .unwrap();
        let again = fx
            .mini
            .create_atomic_stream("new.bin", AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"again")
            });
        assert!(
            matches!(&again, Err(ChanError::PathAlreadyExists(path)) if path == "new.bin"),
            "{again:?}"
        );
        assert_eq!(fx.mini.judge_file("new.bin").unwrap().size(), 5);
        fx.mini
            .write_atomic_stream_judged("new.bin", AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"second")
            })
            .unwrap();
        assert_eq!(stdfs::read(fx.root.join("new.bin")).unwrap(), b"second");
        assert!(matches!(
            fx.mini.judge_file("/new.bin"),
            Err(ChanError::PathEscape)
        ));
        assert!(matches!(
            fx.mini
                .create_atomic_stream("/x.bin", AtomicWriteKind::Bytes, |sink| {
                    sink.write_chunk(b"x")
                }),
            Err(ChanError::PathEscape)
        ));
    }
}

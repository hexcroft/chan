//! The fs listing's and the inspector's reads of the workspace root: the
//! tree the walk filter leaves, each path's class, and each file's identity
//! on disk. Each reads the physical root of the workspace the view pins and
//! runs the view's final check once its work is done. A caller that holds a
//! whole list of paths reads it in one call with one check.

use std::path::Path;

use chan_workspace::{ChanError, PathClass, TreeEntry};

use super::{ReadRefused, WorkspaceReadView};
use crate::state::StateAccessError;

/// What a file is on disk, for counting a set of files once each.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DiskIdentity {
    /// Equal for two paths that name one regular file through hard links;
    /// `None` for any other kind of file, and where the platform gives no
    /// inode.
    pub(crate) link_key: Option<(u64, u64)>,
    /// The length the file's own metadata gives, a symlink's and not its
    /// target's.
    pub(crate) len: u64,
}

impl WorkspaceReadView {
    /// Every entry of the tree, from the live disk, but for the directories
    /// the workspace's walk filter skips and what lies under them. Blocking:
    /// it walks the root.
    pub(crate) fn list_tree_filtered(&self) -> Result<Vec<TreeEntry>, ReadRefused<ChanError>> {
        let workspace = &self.pinned;
        let outcome =
            chan_workspace::fs_ops::list_tree_filtered(workspace.root(), workspace.walk_filter());
        self.settle(outcome)
    }

    /// The class of the path `rel` (the root itself for the empty string),
    /// read without opening it.
    pub(crate) fn path_class(&self, rel: &str) -> Result<PathClass, ReadRefused<ChanError>> {
        let outcome = chan_workspace::fs_ops::classify_path(self.pinned.root(), rel);
        self.settle(outcome)
    }

    /// The class of each path of `rels`, in their order, as
    /// [`path_class`](Self::path_class) reads one: a path that could not be
    /// classified answers its own error, and the view's final check runs
    /// once, after the last.
    pub(crate) fn path_classes(
        &self,
        rels: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Result<Vec<chan_workspace::Result<PathClass>>, StateAccessError> {
        let root = self.pinned.root();
        let classes = rels
            .into_iter()
            .map(|rel| chan_workspace::fs_ops::classify_path(root, rel.as_ref()))
            .collect();
        self.still_current()?;
        Ok(classes)
    }

    /// The identity on disk of each file of `rels`, in their order: `None`
    /// for a file whose metadata could not be read. The first path that
    /// does not name a place under the root fails the whole read. The
    /// view's final check runs once, after the last.
    pub(crate) fn disk_identities(
        &self,
        rels: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Result<Vec<Option<DiskIdentity>>, ReadRefused<ChanError>> {
        let root = self.pinned.root();
        let outcome = rels
            .into_iter()
            .map(|rel| disk_identity_at(root, rel.as_ref()))
            .collect();
        self.settle(outcome)
    }
}

/// The identity of the file at `rel` under `root`, from its own metadata.
fn disk_identity_at(root: &Path, rel: &str) -> chan_workspace::Result<Option<DiskIdentity>> {
    let abs = chan_workspace::fs_ops::resolve_safe(root, rel)?;
    Ok(std::fs::symlink_metadata(&abs)
        .ok()
        .map(|meta| DiskIdentity {
            link_key: inode_key(&meta),
            len: meta.len(),
        }))
}

#[cfg(unix)]
fn inode_key(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    if !meta.is_file() {
        return None;
    }
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn inode_key(_meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chan_workspace::Library;
    use tempfile::TempDir;

    use super::super::super::TenantWorkspace;
    use super::*;

    /// A tenant of its own over a fresh workspace with one note, with what
    /// keeps the two on disk.
    struct Fixture {
        _config: TempDir,
        _root: TempDir,
        tenant: TenantWorkspace,
    }

    fn fixture() -> Fixture {
        let config = TempDir::new().expect("config dir");
        let root = TempDir::new().expect("workspace root");
        let library = Library::open_at(config.path().join("config.toml")).expect("library");
        library.register_workspace(root.path()).expect("register");
        let workspace = library.open_workspace(root.path()).expect("open workspace");
        workspace
            .write_text("notes/a.md", "# a note\n")
            .expect("a note");
        let tenant = TenantWorkspace::test_over(library, Arc::clone(&workspace));
        Fixture {
            _config: config,
            _root: root,
            tenant,
        }
    }

    /// What the final check, or a read that only the check can refuse,
    /// answered.
    fn told_check<T>(answer: Result<T, StateAccessError>) -> String {
        match answer {
            Ok(_) => "current".into(),
            Err(StateAccessError::Busy) => "busy".into(),
            Err(StateAccessError::Missing) => "missing".into(),
            Err(StateAccessError::Reopening) => "reopening".into(),
        }
    }

    /// What a read that can fail of its own answered.
    fn told<T>(answer: Result<T, ReadRefused<ChanError>>) -> String {
        match answer {
            Ok(_) => "current".into(),
            Err(ReadRefused::Stale(error)) => told_check::<()>(Err(error)),
            Err(ReadRefused::Failed(error)) => format!("failed: {error}"),
        }
    }

    /// Every listing read answers as the final check does, with nothing of
    /// what it read, on a view of a generation the gate has left, though the
    /// cell still holds the workspace it read. The same reads answer on the
    /// view before that, and on a view taken after.
    #[test]
    fn every_listing_read_of_a_view_that_is_not_current_answers_as_the_check() {
        let fx = fixture();
        let answers = |view: &WorkspaceReadView| {
            [
                told(view.list_tree_filtered()),
                told(view.path_class("notes/a.md")),
                told_check(view.path_classes(["notes/a.md"])),
                told(view.disk_identities(["notes/a.md"])),
            ]
        };
        let kept = fx.tenant.read_view().expect("a filled cell");
        let before = answers(&kept);
        fx.tenant.gate.test_advance_generation();
        let stale = answers(&kept);
        let fresh = answers(&fx.tenant.read_view().expect("a filled cell"));
        let all = |answer: &str| -> [String; 4] { std::array::from_fn(|_| answer.to_string()) };
        assert_eq!(
            (before, stale, fresh),
            (all("current"), all("busy"), all("current")),
            "[list_tree_filtered, path_class, path_classes, disk_identities] on (the view in its \
             generation, the same view once the gate left it, a view taken after)"
        );
    }

    /// The batch reads answer each path in the order given: a class or an
    /// error for each path, and for each file an identity whose link key
    /// two hard links to one file share and a symlink lacks, with the
    /// symlink's own length. A path outside the root fails the identities.
    #[cfg(unix)]
    #[test]
    fn the_batch_reads_answer_each_path_in_order() {
        let fx = fixture();
        let notes = fx._root.path().join("notes");
        std::fs::hard_link(notes.join("a.md"), notes.join("b.md")).expect("a hard link");
        std::os::unix::fs::symlink("a.md", notes.join("link.md")).expect("a symlink");
        let view = fx.tenant.read_view().expect("a filled cell");
        let classes: Vec<String> = view
            .path_classes(["notes/link.md", "notes/gone.md", "notes", "notes/a.md"])
            .expect("a current view")
            .into_iter()
            .map(|class| match class {
                Ok(class) => format!("{:?}", class.kind),
                Err(_) => "error".into(),
            })
            .collect();
        let identities = view
            .disk_identities(["notes/a.md", "notes/b.md", "notes/link.md"])
            .expect("a current view");
        let shown: Vec<(bool, u64)> = identities
            .iter()
            .map(|identity| {
                let identity = identity.expect("metadata of a listed file");
                (identity.link_key.is_some(), identity.len)
            })
            .collect();
        let shared = identities[0].and_then(|identity| identity.link_key)
            == identities[1].and_then(|identity| identity.link_key);
        assert_eq!(
            (
                classes,
                shown,
                shared,
                told(view.disk_identities(["notes/a.md", "../outside.md"]))
            ),
            (
                vec![
                    "Symlink".to_string(),
                    "error".into(),
                    "Directory".into(),
                    "RegularFile".into()
                ],
                vec![(true, 9), (true, 9), (false, 4)],
                true,
                format!("failed: {}", ChanError::PathEscape)
            ),
            "(the classes of a symlink, a missing path, a directory and a file; whether each \
             file's identity has a link key, and its length; whether the two hard links share \
             theirs; the identities of a set with a path outside the root)"
        );
    }
}

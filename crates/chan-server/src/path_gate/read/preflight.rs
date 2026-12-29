//! What the boot overlay reads of a workspace beside its readiness and its
//! indexer's status: the index's counts, whether a recovery pass has a
//! claimant, and the source-control kind at the root.

use chan_workspace::IndexStats;

use super::WorkspaceReadView;
use crate::state::StateAccessError;

/// The overlay's reads. The index's counts and the recovery's claimant are
/// the workspace's own and run no final check, as the forwards beside the
/// view do; the source-control kind is read at the physical root, so it
/// runs the check.
impl WorkspaceReadView {
    /// The index's counts
    /// ([`Workspace::index_stats`](chan_workspace::Workspace::index_stats)).
    pub(crate) fn index_stats(&self) -> chan_workspace::Result<IndexStats> {
        self.pinned.index_stats()
    }

    /// Whether a recovery pass waits with nothing assigned to claim it
    /// ([`Workspace::recovery_is_unowned`](chan_workspace::Workspace::recovery_is_unowned)).
    pub(crate) fn recovery_is_unowned(&self) -> bool {
        self.pinned.recovery_is_unowned()
    }

    /// The source-control kind at the workspace root (`git`, `hg` or `svn`),
    /// or `None`. It runs the view's final check once it has looked.
    /// Blocking: it probes the root.
    pub(crate) fn scm_kind(&self) -> Result<Option<String>, StateAccessError> {
        let kind = detect_scm(self.pinned.root());
        self.still_current()?;
        Ok(kind)
    }
}

/// Source-control kind at the workspace root, mirroring chan's own walk: a
/// read-only existence probe on the well-known VCS marker dir, no climb above
/// the root. This is a metadata check at the sandboxed root, not a content
/// read or write, so it stays clear of the workspace write boundary.
fn detect_scm(root: &std::path::Path) -> Option<String> {
    for (kind, dir) in [("git", ".git"), ("hg", ".hg"), ("svn", ".svn")] {
        if root.join(dir).exists() {
            return Some(kind.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use chan_workspace::Library;
    use tempfile::TempDir;

    use super::*;
    use crate::path_gate::TenantWorkspace;

    #[test]
    fn detect_scm_finds_git_then_none() {
        let dir = TempDir::new().unwrap();
        assert_eq!(detect_scm(dir.path()), None);
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        assert_eq!(detect_scm(dir.path()).as_deref(), Some("git"));
    }

    /// What a look at the source-control kind answered: the kind, `none`,
    /// or the check's refusal.
    fn told(answer: Result<Option<String>, StateAccessError>) -> String {
        match answer {
            Ok(Some(kind)) => kind,
            Ok(None) => "none".into(),
            Err(StateAccessError::Busy) => "busy".into(),
            Err(StateAccessError::Missing) => "missing".into(),
            Err(StateAccessError::Reopening) => "reopening".into(),
        }
    }

    /// The source-control kind read through a view of a generation the gate
    /// has left answers as the final check does, though the cell still
    /// holds the workspace whose root it probed; the view before that, and
    /// a view taken after, read the kind.
    #[test]
    fn the_scm_kind_through_a_view_that_is_not_current_answers_as_the_check() {
        let config = TempDir::new().expect("config dir");
        let root = TempDir::new().expect("workspace root");
        let library = Library::open_at(config.path().join("config.toml")).expect("library");
        library.register_workspace(root.path()).expect("register");
        let workspace = library.open_workspace(root.path()).expect("open workspace");
        std::fs::create_dir(root.path().join(".git")).expect("a git marker");
        let tenant = TenantWorkspace::test_over(library, workspace);
        let kept = tenant.read_view().expect("a filled cell");
        let before = told(kept.scm_kind());
        tenant.gate.test_advance_generation();
        let stale = told(kept.scm_kind());
        let fresh = told(tenant.read_view().expect("a filled cell").scm_kind());
        assert_eq!(
            (before.as_str(), stale.as_str(), fresh.as_str()),
            ("git", "busy", "git"),
            "(the view in its generation, the same view once the gate left it, a view taken \
             after)"
        );
    }
}

//! Reads of the workspace's root for the control socket's commands: where
//! an absolute path lies under it, and the root's own spelling.
//!
//! Neither runs the view's final check. Both read the root alone, which is
//! the tenant's for as long as the tenant lives, a reset or an import
//! reopening against it, so a view kept across one answers what a fresh
//! view would.

use std::path::Path;

use super::WorkspaceReadView;
use crate::path_gate::control::{abs_to_workspace_rel, WorkspaceRelError};

impl WorkspaceReadView {
    /// Where the absolute path `requested` lies under the workspace's root,
    /// as a `/`-separated name relative to it, the empty name for the root
    /// itself, or why it has no such name ([`abs_to_workspace_rel`]).
    /// Blocking: it canonicalizes the root and the path.
    pub(crate) fn workspace_rel(&self, requested: &Path) -> Result<String, WorkspaceRelError> {
        abs_to_workspace_rel(self.pinned.root(), requested)
    }

    /// The workspace's root in the platform's spelling, converted lossily:
    /// a name to show and to key a window of the workspace by. Nothing
    /// opens it.
    pub(crate) fn root_display(&self) -> String {
        self.pinned.root().to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    use chan_workspace::Library;
    use tempfile::TempDir;

    use super::*;
    use crate::path_gate::TenantWorkspace;

    /// A path is named against the view's own root: a file under it by its
    /// relative name, the root by the empty name, and a path outside it as
    /// an escape.
    #[test]
    fn a_path_is_named_against_the_views_root() {
        let config = TempDir::new().expect("config dir");
        let root = TempDir::new().expect("workspace root");
        let outside = TempDir::new().expect("a directory outside the workspace");
        let library = Library::open_at(config.path().join("config.toml")).expect("library");
        library.register_workspace(root.path()).expect("register");
        let workspace = library.open_workspace(root.path()).expect("open workspace");
        let view = TenantWorkspace::test_over(library, workspace)
            .read_view()
            .expect("a filled cell");
        std::fs::create_dir_all(root.path().join("notes")).expect("notes dir");
        std::fs::write(root.path().join("notes/a.md"), "x").expect("a file");
        assert_eq!(
            (
                view.workspace_rel(&root.path().join("notes/a.md")),
                view.workspace_rel(root.path()),
                view.workspace_rel(&outside.path().join("secret")),
            ),
            (
                Ok("notes/a.md".to_owned()),
                Ok(String::new()),
                Err(WorkspaceRelError::Escape),
            ),
            "(a file under the root, the root itself, a path outside it)"
        );
    }
}

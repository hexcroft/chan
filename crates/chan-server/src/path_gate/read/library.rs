//! Reads of the library's registry. Its rows carry every registered root,
//! so the handle and the rows stay here: a read projects the strings its
//! caller shows and nothing else.

use super::super::TenantWorkspace;
use super::WorkspaceReadView;
use crate::state::StateAccessError;

/// What the registry tells of the workspace a view pins: its root as a
/// display string, and the label and the metadata key of its row where the
/// registry has one.
pub(crate) struct WorkspaceEntry {
    /// The root in the platform's path spelling, converted lossily.
    pub(crate) root: String,
    /// The last component of the registered root.
    pub(crate) label: Option<String>,
    /// The row's storage key under the chan home's `workspaces` directory.
    pub(crate) metadata_key: Option<String>,
}

impl TenantWorkspace {
    /// The registry's entry for the workspace `view` pins: the row whose
    /// root is the pinned workspace's, found here and projected before it
    /// answers. It refuses a view of another tenant, and runs the view's
    /// final check.
    pub(crate) fn workspace_entry(
        &self,
        view: &WorkspaceReadView,
    ) -> Result<WorkspaceEntry, StateAccessError> {
        self.own_view(view)?;
        let workspaces = self.library.list_workspaces();
        let workspace_root = view.pinned.root();
        let entry = workspaces
            .iter()
            .find(|d| d.root_path.as_path() == workspace_root);
        let root = workspace_root.to_string_lossy().into_owned();
        let entry = WorkspaceEntry {
            root,
            label: entry
                .and_then(|e| e.root_path.file_name())
                .and_then(|name| name.to_str())
                .map(str::to_string),
            metadata_key: entry.map(|e| e.metadata_key.clone()),
        };
        view.still_current()?;
        Ok(entry)
    }
}

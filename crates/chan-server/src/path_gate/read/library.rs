//! Reads of the library's registry. Its rows carry every registered root,
//! so the handle and the rows stay here: a read projects the strings its
//! caller shows and nothing else.

use chan_workspace::MetadataExportOptions;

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

/// One row of the registry as display strings.
pub(crate) struct RegisteredWorkspace {
    /// The registered root in the platform's path spelling, converted
    /// lossily.
    pub(crate) path: String,
    /// The row's storage key under the chan home's `workspaces` directory.
    pub(crate) metadata_key: String,
    /// When a serve last saw the workspace, as an RFC 3339 timestamp.
    pub(crate) last_seen_at: String,
}

/// A metadata archive of the tenant's workspace, read into memory.
pub(crate) struct MetadataExport {
    /// The archive's bytes.
    pub(crate) bytes: Vec<u8>,
    /// The metadata key the archive's manifest names as its source.
    pub(crate) source_metadata_key: String,
    /// The archive's entry count, its directories and manifest included.
    pub(crate) files: usize,
    /// The uncompressed size of the archive's regular files.
    pub(crate) size: u64,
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

    /// The library's transfer ceiling, captured when it opened
    /// ([`Library::transfer_max_bytes`](chan_workspace::Library::transfer_max_bytes)).
    /// It reads no cell, so a tenant with no workspace answers it too.
    pub(crate) fn transfer_max_bytes(&self) -> u64 {
        self.library.transfer_max_bytes()
    }

    /// Every registered workspace, most recent first, as display strings
    /// built here: the rows themselves stay in this module tree. It reads no
    /// cell, so a tenant with no workspace answers it too.
    pub(crate) fn known_workspaces(&self) -> Vec<RegisteredWorkspace> {
        self.library
            .list_workspaces()
            .into_iter()
            .map(|d| RegisteredWorkspace {
                path: d.root_path.to_string_lossy().into_owned(),
                metadata_key: d.metadata_key,
                last_seen_at: d.last_seen_at.to_rfc3339(),
            })
            .collect()
    }

    /// A metadata archive of the tenant's root, stamped with `chan_version`,
    /// written to a private temporary directory and read back into memory
    /// ([`Library::export_metadata_archive`](chan_workspace::Library::export_metadata_archive)).
    /// It reads the library and the root and no cell, so it answers beside a
    /// reset or an import that holds the cell. Blocking: it writes and reads
    /// the archive.
    pub(crate) fn export_metadata(
        &self,
        chan_version: String,
    ) -> chan_workspace::Result<MetadataExport> {
        let tmp = tempfile::tempdir()?;
        let archive = tmp.path().join("chan-metadata.tar.zst");
        let report = self.library.export_metadata_archive(
            &self.root,
            &archive,
            MetadataExportOptions { chan_version },
        )?;
        let bytes = std::fs::read(&archive)?;
        Ok(MetadataExport {
            bytes,
            source_metadata_key: report.manifest.source_metadata_key,
            files: report.files,
            size: report.bytes,
        })
    }
}

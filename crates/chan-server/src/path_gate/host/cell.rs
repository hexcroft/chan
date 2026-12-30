//! The host's handle on a tenant's workspace cell ([`CellHandle`]).

use std::sync::{Arc, Weak};

use chan_workspace::Workspace;

use crate::path_gate::WorkspaceCell;
use crate::state::AppState;

/// Route-layer implementation of chan-library's `WorkspaceCellHandle`: drives a
/// tenant's `WorkspaceCell` (which owns the search indexer) on the host's
/// behalf without exposing the concrete cell type.
///
/// A storage reset or a metadata import holds the cell's write guard for as
/// long as its drain, its operation and its reopen take. The host calls
/// `workspace` and `cancel_reindex` from runtime workers and under its
/// routing map's read guard, so neither waits for the cell.
///
/// It reaches the tenant's editors through `state`, weakly: the host keeps
/// the app state alive through the tenant's keepalive, not through this.
pub(super) struct CellHandle {
    pub(super) cell: Arc<crate::path_gate::WorkspaceCellLock>,
    pub(super) state: Weak<AppState>,
}

impl chan_library::WorkspaceCellHandle for CellHandle {
    /// None beside a held cell, as for a cell that holds no workspace.
    fn workspace(&self) -> Option<Arc<Workspace>> {
        let cell = self.cell.try_read().ok()?;
        Some(cell.as_ref()?.workspace.clone())
    }

    /// Skipped beside a held cell. The host follows each cancel with
    /// `clear`, which waits for the cell and cancels the indexer it then
    /// holds.
    fn cancel_reindex(&self) {
        if let Ok(cell) = self.cell.try_read() {
            if let Some(cell) = cell.as_ref() {
                cell.indexer.cancel();
            }
        }
    }

    /// The tenant's one hold in flight is claimed here, without waiting;
    /// the hold waits for a cell a reset or an import holds within its own
    /// bound.
    fn hold_editors(&self) -> Option<chan_library::PendingHold> {
        let Some(state) = self.state.upgrade() else {
            return Some(Box::pin(async {
                Ok((Box::new(()) as chan_library::EditorHold, Vec::new()))
            }));
        };
        let claim = crate::path_gate::lifecycle::metadata::HoldClaim::take(&state)?;
        Some(Box::pin(async move {
            let _claim = claim;
            let (freeze, unrecorded) =
                crate::path_gate::lifecycle::metadata::hold_editors(state).await?;
            Ok((Box::new(freeze) as chan_library::EditorHold, unrecorded))
        }))
    }

    /// Waits for a held cell without a thread; the teardown of what the
    /// cell held, which joins the recovery worker and the watcher, is a job
    /// of the blocking pool.
    fn clear(&self) -> chan_library::ClearCell {
        let cell = Arc::clone(&self.cell);
        Box::pin(async move {
            let cell = cell.write().await.take()?;
            tokio::task::spawn_blocking(move || {
                let WorkspaceCell {
                    workspace,
                    watch_handle,
                    indexer,
                } = cell;
                // Hosted shutdown stops tenant tasks and drops socket owners
                // before clearing this cell. Release its strong workspace
                // owners so the subsequent lock-release check can complete.
                indexer.cancel();
                workspace.stop_open_recovery();
                drop(watch_handle);
                drop(indexer);
                // Capture the lock dir before dropping the workspace: the
                // flock-free wait needs it, and the workspace is gone by then.
                let lock_dir = workspace.paths().lock.clone();
                let weak = Arc::downgrade(&workspace);
                drop(workspace);
                (weak, lock_dir)
            })
            .await
            .ok()
        })
    }
}

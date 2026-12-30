//! A tenant's live editor sessions on the wire: the document socket and its
//! HTTP twin (`doc`) and the drawing socket (`scene`), with the frame enums
//! each session registry fans out to its attachments.
//!
//! Beside them, the tenant's background entries, each a fn here over the
//! tenant's workspace: the two flushers and the two reconcilers
//! ([`spawn_doc_flusher`], [`spawn_doc_reconciler`], [`spawn_scene_flusher`],
//! [`spawn_scene_reconciler`]), the load of the recovery records
//! ([`load_recoveries`]) and the cancel of a reindex at the shutdown
//! ([`cancel_reindex_at_shutdown`]). There is no other: each runs the one
//! pass it is named for, and none takes an operation, a verb or a closure to
//! run. None runs for a request: a pass that works on a path admits it at
//! the tenant's gate, a session or a record at a time.

use std::sync::Arc;

use chan_workspace::{WatchEvent, Workspace};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;

use crate::path_gate::collab_sessions::RecordsFirst;
use crate::path_gate::doc_sessions::recovery::GoneFiles;
use crate::path_gate::{doc_sessions, scene_sessions, TenantWorkspace, WorkspaceCellLock};
use crate::self_writes::SelfWrites;

pub(crate) mod doc;
pub(crate) mod scene;

/// The first step of a tenant's close at its shutdown, as its two flushers
/// share it ([`RecordsFirst`]): whichever flusher is told to stop first
/// freezes both registries and writes the record of every session of both
/// kinds, and the other waits for that. One is built per tenant
/// ([`flusher_stop`]) and a clone handed to each flusher, which are its only
/// holders: the freezes it takes end once both flushers have.
#[derive(Clone)]
pub(crate) struct FlusherStop(Arc<RecordsFirst>);

/// The stop `tenant`'s two flushers share, over its document and drawing
/// registries. `stop` is the tenant's stop, whose kind decides how the
/// flushers' closes end their sessions.
pub(in crate::path_gate) fn flusher_stop(
    tenant: &TenantWorkspace,
    stop: Arc<chan_library::TenantStop>,
) -> FlusherStop {
    FlusherStop(Arc::new(RecordsFirst::new(
        Arc::clone(&tenant.docs),
        Arc::clone(&tenant.scenes),
        stop,
    )))
}

/// Spawn `tenant`'s document flusher
/// ([`spawn_flusher`](doc_sessions::spawn_flusher)) over its document
/// registry and its cell: debounced writes of dirty sessions, the
/// detach-grace reaper, and at `shutdown` the close of every session, after
/// the step `stop` shares with the drawing flusher.
pub(in crate::path_gate) fn spawn_doc_flusher(
    tenant: &TenantWorkspace,
    self_writes: Arc<SelfWrites>,
    shutdown: watch::Receiver<bool>,
    stop: FlusherStop,
) -> JoinHandle<()> {
    let recovery = super::moves::recovery::run(tenant.clone(), shutdown.clone());
    let docs = doc_sessions::spawn_flusher(
        Arc::clone(&tenant.docs),
        Arc::clone(&tenant.cell),
        self_writes,
        shutdown,
        Some(stop.0),
    );
    tokio::spawn(async move {
        let (result, ()) = tokio::join!(docs, recovery);
        if let Err(error) = result {
            tracing::error!(%error,"document flusher stopped unexpectedly");
        }
    })
}

/// Spawn `tenant`'s document reconciler
/// ([`spawn_reconciler`](doc_sessions::spawn_reconciler)) over its document
/// registry and its cell: each of `events`, the raw watcher feed, folded
/// into the live sessions until `shutdown`.
pub(in crate::path_gate) fn spawn_doc_reconciler(
    tenant: &TenantWorkspace,
    events: broadcast::Receiver<WatchEvent>,
    shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    doc_sessions::spawn_reconciler(
        Arc::clone(&tenant.docs),
        Arc::clone(&tenant.cell),
        events,
        shutdown,
    )
}

/// Spawn `tenant`'s drawing flusher
/// ([`spawn_flusher`](scene_sessions::spawn_flusher)) over its drawing
/// registry and its cell, as [`spawn_doc_flusher`] does for the documents.
pub(in crate::path_gate) fn spawn_scene_flusher(
    tenant: &TenantWorkspace,
    self_writes: Arc<SelfWrites>,
    shutdown: watch::Receiver<bool>,
    stop: FlusherStop,
) -> JoinHandle<()> {
    scene_sessions::spawn_flusher(
        Arc::clone(&tenant.scenes),
        Arc::clone(&tenant.cell),
        self_writes,
        shutdown,
        Some(stop.0),
    )
}

/// Spawn `tenant`'s drawing reconciler
/// ([`spawn_reconciler`](scene_sessions::spawn_reconciler)) over its drawing
/// registry and its cell, as [`spawn_doc_reconciler`] does for the
/// documents.
pub(in crate::path_gate) fn spawn_scene_reconciler(
    tenant: &TenantWorkspace,
    events: broadcast::Receiver<WatchEvent>,
    shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    scene_sessions::spawn_reconciler(
        Arc::clone(&tenant.scenes),
        Arc::clone(&tenant.cell),
        events,
        shutdown,
    )
}

/// Load the editor recovery records a previous process (or the sessions
/// this one closed) left for `workspace`, documents and drawings, into
/// `tenant`'s registries. Called before the workspace serves a request: at
/// startup and at every fill of the cell, which its write guard keeps from
/// handlers until it returns. Each path's lock is awaited without a thread,
/// and only then is that record's filesystem work a job of the blocking
/// pool, so an attach that holds a path while its own read waits for a
/// thread of the pool always gets one.
///
/// It is handed the workspace and reads no cell: at startup the caller
/// holds the workspace it opened, and at a fill the cell's write guard is
/// the caller's own.
///
/// This is the start's load: it reads the generation of `tenant`'s gate
/// once, before its first admission, and admits every record in it
/// ([`load_recoveries_at`]). The gate is closed until the load returns and
/// the router serves nothing before, so no root fence begins another
/// generation meanwhile.
pub(in crate::path_gate) async fn load_recoveries(
    tenant: &TenantWorkspace,
    workspace: &Arc<Workspace>,
) {
    let expected = tenant.gate.generation();
    load_recoveries_at(tenant, workspace, expected).await;
}

/// [`load_recoveries`], each record admitted in the generation `expected`:
/// at a fill, the one its owner's first root fence began.
pub(in crate::path_gate) async fn load_recoveries_at(
    tenant: &TenantWorkspace,
    workspace: &Arc<Workspace>,
    expected: u64,
) {
    #[cfg(test)]
    crate::mcp_bridge::readiness::recovery_load(workspace.root()).await;
    load_recoveries_with(tenant, workspace, GoneFiles::Draft, expected).await;
}

/// [`load_recoveries`], doing `gone` with a record whose file is gone, each
/// record admitted in the generation `expected`, in the operation of its
/// caller: the tenant's start, a reset or an import that fills the cell, or
/// the tenant's own ask for its workspace.
pub(in crate::path_gate) async fn load_recoveries_with(
    tenant: &TenantWorkspace,
    workspace: &Arc<Workspace>,
    gone: GoneFiles,
    expected: u64,
) {
    crate::path_gate::entry(async {
        if !super::moves::load(&tenant.gate, workspace, expected).await {
            return;
        }
        tenant
            .docs
            .load_recoveries_with(workspace, gone, expected)
            .await;
        tenant
            .scenes
            .load_recoveries_with(workspace, gone, expected)
            .await;
    })
    .await;
}

/// Spawn the standalone serve's side task over `tenant`'s cell: once the
/// shutdown signal fires, cancel any in-flight reindex of the indexer the
/// cell holds. The flag is checked at per-file boundaries inside
/// `Workspace::reindex`, so the blocking task lands within at most one
/// file's worth of work and the runtime drop can return cleanly.
///
/// The task looks into the cell without waiting for it, and while a storage
/// reset or a metadata import holds the cell it looks again every
/// [`CELL_RETRY`](doc_sessions::CELL_RETRY): a wait for the cell would keep
/// a runtime worker for as long as the hold lasts, and a look that gave up
/// would miss the indexer the swap plants when it lets the cell go.
///
/// The task has no bound of its own. It ends when the cell reads, when a
/// holder that panicked poisoned it, or when the runtime drops it, so it
/// lasts as long as the hold it waits out. A storage reset's waits are each
/// bounded by `RESET_DRAIN_DEADLINE` and a metadata import's by
/// `IMPORT_DRAIN_DEADLINE` (`lifecycle::storage`, `lifecycle::metadata`). A
/// listener's graceful drain has a `SHUTDOWN_GRACE` deadline after the
/// signal (`signal`).
pub(in crate::path_gate) fn cancel_reindex_at_shutdown(
    tenant: &TenantWorkspace,
    shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(reindex_cancel(Arc::clone(&tenant.cell), shutdown))
}

/// The task [`cancel_reindex_at_shutdown`] spawns.
async fn reindex_cancel(
    workspace_cell: Arc<WorkspaceCellLock>,
    mut shutdown: watch::Receiver<bool>,
) {
    let _ = shutdown.wait_for(|stop| *stop).await;
    loop {
        if let Ok(cell) = workspace_cell.try_read() {
            if let Some(cell) = cell.as_ref() {
                cell.indexer.cancel();
            }
            return;
        }
        tokio::time::sleep(crate::path_gate::doc_sessions::CELL_RETRY).await;
    }
}

/// The task [`cancel_reindex_at_shutdown`] spawns, over a bare `cell`: what
/// a test that builds a cell and no tenant runs.
#[cfg(test)]
pub(in crate::path_gate) fn test_cancel_reindex_over(
    cell: &Arc<WorkspaceCellLock>,
    shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(reindex_cancel(Arc::clone(cell), shutdown))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chan_workspace::Library;
    use tempfile::TempDir;

    use super::*;

    /// How long a wait the test expects to end lasts at most. A green run
    /// ends each by the order of its events, long before this.
    const HANG_GUARD: Duration = Duration::from_secs(30);

    /// A tenant of its own over a fresh workspace, with what keeps the two
    /// on disk.
    fn a_tenant() -> ([TempDir; 2], TenantWorkspace) {
        let config = TempDir::new().expect("config dir");
        let root = TempDir::new().expect("workspace root");
        let library = Library::open_at(config.path().join("config.toml")).expect("library");
        library.register_workspace(root.path()).expect("register");
        let workspace = library.open_workspace(root.path()).expect("open workspace");
        (
            [config, root],
            TenantWorkspace::test_over(library, workspace),
        )
    }

    /// Whether `tenant`'s documents and its drawings are frozen, in that
    /// order.
    fn frozen(tenant: &TenantWorkspace) -> (bool, bool) {
        (tenant.docs.freezes().held(), tenant.scenes.freezes().held())
    }

    /// The stop the two flushers are handed is one step over both of the
    /// tenant's registries. Whichever flusher is told to stop first, and
    /// alone, freezes the registry of the other kind with its own, and the
    /// freezes last while the other flusher runs and end once both have.
    #[tokio::test]
    async fn either_flusher_told_to_stop_takes_the_one_stop_over_both_registries() {
        for documents_first in [true, false] {
            let (_dirs, tenant) = a_tenant();
            let stop = flusher_stop(&tenant, Arc::default());
            let self_writes = Arc::new(SelfWrites::new());
            let (tell_documents, documents_told) = watch::channel(false);
            let (tell_drawings, drawings_told) = watch::channel(false);
            let documents = spawn_doc_flusher(
                &tenant,
                Arc::clone(&self_writes),
                documents_told,
                stop.clone(),
            );
            let drawings = spawn_scene_flusher(&tenant, self_writes, drawings_told, stop);
            assert_eq!(
                frozen(&tenant),
                (false, false),
                "fixture: a registry frozen before either flusher is told to stop"
            );

            let (tell_first, first, tell_second, second) = if documents_first {
                (tell_documents, documents, tell_drawings, drawings)
            } else {
                (tell_drawings, drawings, tell_documents, documents)
            };
            tell_first.send(true).expect("the first flusher listens");
            tokio::time::timeout(HANG_GUARD, first)
                .await
                .expect("the flusher told to stop did not end")
                .expect("the first flusher's task");
            assert_eq!(
                frozen(&tenant),
                (true, true),
                "(documents, drawings) frozen once the first flusher told to stop has ended, \
                 the documents' first: {documents_first}"
            );
            assert!(
                !second.is_finished(),
                "fixture: the flusher that was not told to stop ended"
            );

            tell_second.send(true).expect("the second flusher listens");
            tokio::time::timeout(HANG_GUARD, second)
                .await
                .expect("the second flusher told to stop did not end")
                .expect("the second flusher's task");
            assert_eq!(
                frozen(&tenant),
                (false, false),
                "(documents, drawings) frozen after both flushers have ended, the \
                 documents' first: {documents_first}"
            );
        }
    }
}

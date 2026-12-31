//! The import of a Chan metadata archive, and the steps a swap of the
//! workspace takes that the storage reset shares: letting the cell's
//! workspace go and waiting for its release, closing, recording and holding
//! the editors, reopening the workspace and installing it in a fresh cell,
//! and the reopen a tenant owes when that fails.

use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

#[cfg(test)]
use axum::extract::State;
use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chan_workspace::{
    MetadataImportOptions, MetadataImportReport, SearchAggression, WatchCallback, WatchHandle,
    Workspace,
};

use crate::bus::{make_progress_broadcast, make_watch_bridge};
use crate::error::{err, err_from};
#[cfg(test)]
use crate::extract::Multipart;
use crate::path_gate::collab_sessions::FreezeHold;
use crate::path_gate::doc_sessions::recovery::{GoneFiles, Unsettled};
use crate::path_gate::indexer::Indexer;
use crate::path_gate::op::{Admit, Admitted, MetadataImport};
#[cfg(test)]
use crate::path_gate::Row;
use crate::path_gate::{Busy, FenceRefused, PathGate, RootFence, TenantWorkspace, WorkspaceCell};
use crate::routes::metadata::unsaved_text_refusal;
use crate::state::AppState;
use crate::terminal_sessions::CloseReason;

/// What an import runs on: an archive of at least one byte and the two flags
/// of the request, each as the request's multipart body carried it, read to
/// its end. An import fences the gate, empties the cell and closes every
/// editor before it reads the archive, so an empty archive is never made
/// into one ([`ImportArchive::new`]).
pub(crate) struct ImportArchive {
    /// The metadata archive, never empty.
    bytes: Vec<u8>,
    /// Whether the workspace is indexed again once the archive is in.
    rescan: bool,
    /// Whether the import goes on where the archive's Git identity is not
    /// the workspace's.
    force_scm: bool,
}

impl ImportArchive {
    /// The input of an import of `bytes` with the request's two flags, or
    /// none where `bytes` is empty.
    pub(crate) fn new(bytes: Vec<u8>, rescan: bool, force_scm: bool) -> Option<Self> {
        if bytes.is_empty() {
            return None;
        }
        Some(Self {
            bytes,
            rescan,
            force_scm,
        })
    }
}

impl TenantWorkspace {
    /// Import a metadata archive into the workspace, `POST
    /// /api/metadata/import`, on the archive and the flags its admit binds
    /// ([`perform_metadata_import`]). The import runs to its end even if the
    /// client drops its request.
    ///
    /// An admit that is not this tenant's own for this operation is refused
    /// before anything of it is read, with nothing imported.
    pub(crate) async fn op_metadata_import(
        &self,
        state: &Arc<AppState>,
        admit: Admit<MetadataImport>,
    ) -> Response {
        let (
            ImportArchive {
                bytes,
                rescan,
                force_scm,
            },
            expected,
        ) = match admit.verify_on(self, state) {
            Ok(Admitted {
                input, expected, ..
            }) => (input, expected),
            Err(refused) => return refused.into_response(),
        };
        // The swap below outlives this call's borrow of the state.
        let state = Arc::clone(state);
        // The import runs on the runtime, its filesystem work on the blocking
        // pool: every wait it makes, for the cell, a path's lock, the editors'
        // writes and the workspace's release, takes no thread of the pool. It
        // runs as a task of its own, so a request dropped while the workspace is
        // out of its cell leaves the swap to put one back.
        let swap = crate::routes::run_to_end("import", async move {
            perform_metadata_import(&state, bytes, rescan, force_scm, expected).await
        });
        match swap.await {
            Ok(Ok(report)) => Json(report).into_response(),
            Ok(Err(e)) => err_from_metadata_import(&e),
            Err(failed) => failed.into_response(),
        }
    }
}

/// The handler of `POST /api/metadata/import` as a test mounts it on a bare
/// route: the route's own handler over a row minted for the test.
#[cfg(test)]
pub(crate) async fn api_metadata_import(
    State(state): State<Arc<AppState>>,
    multipart: Multipart,
) -> Response {
    crate::routes::api_metadata_import(Row::test_minted(&state), State(state), multipart).await
}

#[cfg(not(test))]
pub(super) const IMPORT_DRAIN_DEADLINE: Duration = Duration::from_secs(5);
// Under test, the value of the reset's test bound (`storage`):
// the late-owner fixtures that size it run both routes.
#[cfg(test)]
pub(super) const IMPORT_DRAIN_DEADLINE: Duration = Duration::from_millis(2000);

#[derive(Debug)]
enum MetadataImportError {
    Busy,
    /// The first root fence found the gate past the generation the request
    /// was minted in: another swap ran while this one waited for the cell,
    /// and nothing was changed. Answered as [`Self::Busy`] is, and with
    /// `Retry-After`, which the ordinary busy answer does not carry.
    StaleFirstFence,
    /// The import closes every document and drawing, and these paths hold
    /// text that did not reach their files.
    Unwritten(Unsettled),
    /// The fill of the cell met the gate in another generation than the
    /// import's first root fence began, after the import had closed the
    /// gate and let its workspace go ([`LateStale`]): the cell is empty and
    /// the tenant asks for its workspace again.
    LateStale,
    Core(chan_workspace::ChanError),
    Poisoned(&'static str),
}

#[derive(Debug)]
pub(super) enum WorkspaceCellInstallError {
    Poisoned(&'static str),
}

impl From<WorkspaceCellInstallError> for MetadataImportError {
    fn from(error: WorkspaceCellInstallError) -> Self {
        match error {
            WorkspaceCellInstallError::Poisoned(what) => Self::Poisoned(what),
        }
    }
}

/// The words of an import's busy answer, 409.
const IMPORT_BUSY: &str =
    "workspace busy: in-flight requests still hold the writer lock; retry in a moment";

fn err_from_metadata_import(e: &MetadataImportError) -> Response {
    match e {
        MetadataImportError::Busy => err(StatusCode::CONFLICT, IMPORT_BUSY.into()),
        MetadataImportError::StaleFirstFence => {
            let mut response = err(StatusCode::CONFLICT, IMPORT_BUSY.into());
            response
                .headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static("1"));
            response
        }
        MetadataImportError::Unwritten(unwritten) => unsaved_text_refusal(
            unwritten,
            &[],
            "a failed write or an unresolved conflict",
            "an import closes every open document, so nothing was imported",
        ),
        MetadataImportError::LateStale => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "import interrupted: the workspace is being reopened".into(),
        ),
        MetadataImportError::Core(c) => err_from(c),
        MetadataImportError::Poisoned(what) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{what} poisoned"),
        ),
    }
}

/// Import `archive_bytes` into the tenant's workspace in a swap of its cell,
/// for a request minted in the generation `expected`: the swap's first root
/// fence refuses where the gate has left it.
async fn perform_metadata_import(
    state: &Arc<AppState>,
    archive_bytes: Vec<u8>,
    rescan: bool,
    force_scm: bool,
    expected: u64,
) -> Result<MetadataImportReport, MetadataImportError> {
    perform_metadata_import_with(
        state,
        archive_bytes,
        MetadataImportOptions { rescan, force_scm },
        Arc::new(LiveImportWorkspaceOps),
        expected,
    )
    .await
}

/// The two calls an import makes to chan-workspace once it has let its
/// workspace go, so a test can stand in for either. Each runs on the
/// blocking pool.
trait ImportWorkspaceOps: Send + Sync + 'static {
    fn import_archive(
        &self,
        tenant: &TenantWorkspace,
        archive: &Path,
        options: MetadataImportOptions,
    ) -> chan_workspace::Result<MetadataImportReport>;

    fn open_workspace(&self, tenant: &TenantWorkspace) -> chan_workspace::Result<Arc<Workspace>>;
}

struct LiveImportWorkspaceOps;

impl ImportWorkspaceOps for LiveImportWorkspaceOps {
    fn import_archive(
        &self,
        tenant: &TenantWorkspace,
        archive: &Path,
        options: MetadataImportOptions,
    ) -> chan_workspace::Result<MetadataImportReport> {
        tenant
            .library
            .import_metadata_archive(&tenant.root, archive, options)
    }

    fn open_workspace(&self, tenant: &TenantWorkspace) -> chan_workspace::Result<Arc<Workspace>> {
        tenant.library.open_workspace(&tenant.root)
    }
}

async fn perform_metadata_import_with(
    state: &Arc<AppState>,
    archive_bytes: Vec<u8>,
    options: MetadataImportOptions,
    ops: Arc<impl ImportWorkspaceOps>,
    expected: u64,
) -> Result<MetadataImportReport, MetadataImportError> {
    #[cfg(test)]
    test_swap_hold(state).await;
    let archive = on_the_pool("write the metadata archive", move || {
        let archive = tempfile::Builder::new()
            .prefix("chan-metadata-import-")
            .suffix(".tar.zst")
            .tempfile()?;
        std::fs::write(archive.path(), archive_bytes)?;
        Ok(crate::routes::DropOnPool::new(archive))
    })
    .await
    .map_err(MetadataImportError::Core)?;

    let search_aggression = workspace_search_aggression(state)?;
    // Hold the cell's write guard across the whole import, the same shape
    // as `perform_reset_with`. A concurrent request then reads the held
    // lock as Busy (503 with Retry-After) for the life of the drain,
    // extraction, and reopen; releasing the guard around the empty slot
    // would instead read as Missing, a permanent-looking 500 for a window
    // that clears in seconds. A reopen that fails leaves the slot empty: its
    // error returns below, and the tenant asks for its workspace again
    // ([`owe_a_reopen`]), answering that it is being reopened meanwhile.
    let mut cell_guard = CellWriter::lock(&state.workspace).await;
    // The first root fence, as a reset's: the workspace leaves the cell as the
    // gate closes and begins a new generation, and a fence not had in time
    // answers busy before anything changed. One that finds the gate past the
    // request's generation answers busy too, with `Retry-After`: another swap
    // ran while this one waited for the cell's write guard, and its cell is
    // not this one's to take.
    let fence =
        match crate::path_gate::entry(state.workspace.gate.fence(Some(expected), None)).await {
            Ok(fence) => fence,
            Err(FenceRefused::Busy) => return Err(MetadataImportError::Busy),
            Err(FenceRefused::Stale) => return Err(MetadataImportError::StaleFirstFence),
        };
    let Some(cell) = cell_guard.slot.take() else {
        return Err(MetadataImportError::Busy);
    };
    // The swap's own work, its closes, its records, its restores and its
    // fill, is admitted in the generation this fence begins.
    let owner = fence.close();
    drop(fence);
    let workspace_strong = let_the_cell_go(cell).await;
    let lock_dir = workspace_strong.paths().lock.clone();

    let drain_bound = IMPORT_DRAIN_DEADLINE;
    #[cfg(all(test, unix))]
    let drain_bound = test_wait_bound(
        &workspace_strong.paths().lock,
        RouteWait::Drain,
        drain_bound,
    );
    if !drained(&workspace_strong, drain_bound).await {
        let filled = install_workspace_cell(
            state,
            &mut cell_guard,
            workspace_strong,
            search_aggression,
            owner,
        )
        .await;
        return Err(match filled {
            Ok(()) => MetadataImportError::Busy,
            Err(LateStale) => import_interrupted(state, lock_dir, &ops, search_aggression),
        });
    }
    // As a reset: no push changes a document or a drawing from here on, and
    // text the closing flush cannot write closes nothing and refuses the
    // import, the sessions, their records and the terminals as they were.
    let _frozen = EditorFreeze::new(state);
    // A session whose path was not admitted in time keeps its text and its
    // record, and the import answers busy over the restored cell, as a reset
    // does.
    let Ok(unwritten) =
        close_workspace_sessions(state, &workspace_strong, "import", Keep::Unwritten, owner).await
    else {
        let filled = install_workspace_cell(
            state,
            &mut cell_guard,
            workspace_strong,
            search_aggression,
            owner,
        )
        .await;
        return Err(match filled {
            Ok(()) => MetadataImportError::Busy,
            Err(LateStale) => import_interrupted(state, lock_dir, &ops, search_aggression),
        });
    };
    if !unwritten.paths.is_empty() {
        let filled = install_workspace_cell(
            state,
            &mut cell_guard,
            workspace_strong,
            search_aggression,
            owner,
        )
        .await;
        return Err(match filled {
            Ok(()) => MetadataImportError::Unwritten(unwritten),
            Err(LateStale) => import_interrupted(state, lock_dir, &ops, search_aggression),
        });
    }
    let released = Arc::downgrade(&workspace_strong);
    let_go_of(workspace_strong).await;
    let releasing = match held_past_release(&released, &lock_dir, IMPORT_DRAIN_DEADLINE).await {
        Release::Held(workspace) => {
            let filled =
                install_workspace_cell(state, &mut cell_guard, workspace, search_aggression, owner)
                    .await;
            return Err(match filled {
                Ok(()) => MetadataImportError::Busy,
                Err(LateStale) => import_interrupted(state, lock_dir, &ops, search_aggression),
            });
        }
        Release::LetGo => false,
        Release::LockNotFreed => true,
    };

    let import_result = {
        let (state, ops, archive) = (
            Arc::clone(state),
            Arc::clone(&ops),
            archive.path().to_path_buf(),
        );
        on_the_pool("import the metadata archive", move || {
            ops.import_archive(&state.workspace, &archive, options)
        })
        .await
    };
    let reopened = match reopen_released(IMPORT_DRAIN_DEADLINE, &lock_dir, || {
        let (state, ops) = (Arc::clone(state), Arc::clone(&ops));
        on_the_pool("reopen the workspace", move || {
            ops.open_workspace(&state.workspace)
        })
    })
    .await
    {
        Ok(reopened) => reopened,
        Err(error) => {
            let open: Reopen = Arc::new(move |tenant: &TenantWorkspace| ops.open_workspace(tenant));
            owe_a_reopen(
                state,
                &error,
                IMPORT_DRAIN_DEADLINE,
                lock_dir,
                open,
                search_aggression,
            );
            return Err(MetadataImportError::Core(error));
        }
    };
    let filled = install_workspace_cell(
        state,
        &mut cell_guard,
        reopened.workspace,
        search_aggression,
        owner,
    )
    .await;
    if filled.is_err() {
        return Err(import_interrupted(state, lock_dir, &ops, search_aggression));
    }

    match (import_result, reopened.recovered_from) {
        // The lock this route gave up waiting for was still on its way out
        // when chan-workspace refused the import over it, and is free again
        // by the reopen: a retry finds it free. A lock refusal after the wait
        // saw the lock free is another process's, and answers as that. A
        // lock the reopen waited for is in neither answer: an import that
        // was done answers success over the workspace it reopened.
        (Err(error), _) if releasing && lock_still_held(&error) => Err(MetadataImportError::Busy),
        (Err(error), _) | (Ok(_), Some(error)) => Err(MetadataImportError::Core(error)),
        (Ok(report), None) => Ok(report),
    }
}

/// A late `Stale` at an import's fill ([`LateStale`]): the cell is left
/// empty and the gate closed, the tenant owes its cell a workspace, asked
/// for with the import's own reopen ([`owe_the_workspace`]), and the import
/// answers that it was interrupted.
fn import_interrupted(
    state: &Arc<AppState>,
    lock_dir: std::path::PathBuf,
    ops: &Arc<impl ImportWorkspaceOps>,
    search_aggression: SearchAggression,
) -> MetadataImportError {
    let ops = Arc::clone(ops);
    let open: Reopen = Arc::new(move |tenant: &TenantWorkspace| ops.open_workspace(tenant));
    owe_the_workspace(
        state,
        IMPORT_DRAIN_DEADLINE,
        lock_dir,
        open,
        search_aggression,
    );
    MetadataImportError::LateStale
}

/// How long a tenant waits before it first asks again for the workspace a
/// reset or an import let go and could not reopen, and the most it waits
/// between two asks.
#[cfg(not(test))]
const REOPEN_ASK_FIRST: Duration = Duration::from_secs(1);
#[cfg(not(test))]
const REOPEN_ASK_MOST: Duration = Duration::from_secs(30);
#[cfg(test)]
const REOPEN_ASK_FIRST: Duration = Duration::from_millis(50);
#[cfg(test)]
const REOPEN_ASK_MOST: Duration = Duration::from_millis(400);

/// How a tenant asks for its workspace again: the open its reset or import
/// made, run on the blocking pool.
pub(super) type Reopen =
    Arc<dyn Fn(&TenantWorkspace) -> chan_workspace::Result<Arc<Workspace>> + Send + Sync>;

/// A reset's or an import's reopen failed with `error`, its old workspace let
/// go and the cell empty: unless the workspace is no longer registered, which
/// no reopen mends, the tenant owes its cell a workspace
/// ([`owe_the_workspace`]).
///
/// Called with the swap's write guard still held, so no request sees the cell
/// empty before the tenant owes it.
pub(super) fn owe_a_reopen(
    state: &Arc<AppState>,
    error: &chan_workspace::ChanError,
    bound: Duration,
    lock_dir: std::path::PathBuf,
    open: Reopen,
    search_aggression: SearchAggression,
) {
    if matches!(error, chan_workspace::ChanError::WorkspaceNotRegistered(_)) {
        return;
    }
    owe_the_workspace(state, bound, lock_dir, open, search_aggression);
}

/// The tenant owes its cell a workspace: a reset's or an import's reopen
/// failed, or its fill met a late `Stale` ([`LateStale`]). Requests that
/// find the cell empty then answer that it is being reopened (503 with
/// `Retry-After`) rather than that it is missing, and a task asks for it
/// again after [`REOPEN_ASK_FIRST`], then at twice the last wait up to
/// [`REOPEN_ASK_MOST`], each ask the reopen the swap made within `bound`,
/// with the cell's write guard held, until one fills the cell
/// ([`install_workspace_cell`]), which opens the path gate the swap's first
/// root fence closed: until then it stays closed to ordinary work. The asks
/// end at the tenant's stop and once the tenant is dropped; the task holds
/// the tenant only for an ask.
///
/// Called with the swap's write guard still held, so no request sees the cell
/// empty before the tenant owes it.
pub(super) fn owe_the_workspace(
    state: &Arc<AppState>,
    bound: Duration,
    lock_dir: std::path::PathBuf,
    open: Reopen,
    search_aggression: SearchAggression,
) {
    state
        .workspace
        .reopen_owed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let tenant = Arc::downgrade(state);
    let mut stop = state.shutdown_rx.clone();
    tokio::spawn(async move {
        let mut wait = REOPEN_ASK_FIRST;
        loop {
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = stopped(&mut stop) => return,
            }
            let Some(state) = tenant.upgrade() else {
                return;
            };
            // Each ask is a top-level operation of the path gate's checks.
            let asked = ask_for_the_workspace(&state, bound, &lock_dir, &open, search_aggression);
            if crate::path_gate::top_level(asked).await {
                return;
            }
            wait = (wait * 2).min(REOPEN_ASK_MOST);
        }
    });
}

/// Once the tenant is told to stop. A stop signal whose sender is gone never
/// resolves: the tenant's state is gone with it, which ends the asks.
async fn stopped(stop: &mut tokio::sync::watch::Receiver<bool>) {
    while !*stop.borrow_and_update() {
        if stop.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// One ask of [`owe_the_workspace`]: whether the tenant is done asking, the
/// cell filled (by this ask, or another fill), the workspace no longer
/// registered, or the tenant stopping.
async fn ask_for_the_workspace(
    state: &Arc<AppState>,
    bound: Duration,
    lock_dir: &Path,
    open: &Reopen,
    search_aggression: SearchAggression,
) -> bool {
    let mut cell = CellWriter::lock(&state.workspace).await;
    if cell.slot.is_some() {
        state
            .workspace
            .reopen_owed
            .store(false, std::sync::atomic::Ordering::SeqCst);
        return true;
    }
    if *state.shutdown_rx.borrow() {
        return true;
    }
    let reopened = reopen_released(bound, lock_dir, || {
        let (state, open) = (Arc::clone(state), Arc::clone(open));
        on_the_pool("reopen the workspace", move || open(&state.workspace))
    })
    .await;
    match reopened {
        Ok(reopened) => {
            // The ask is its own owner: its own first root fence, had once
            // the reopen has succeeded, begins the generation its fill is
            // admitted in. It is let go at once: held across the fill, it
            // would keep out the fill's own recovery admissions. Asked for no
            // generation, it is never stale.
            let owner = match reopening_fence(&state.workspace.gate, None).await {
                Ok(fence) => {
                    let owner = fence.close();
                    drop(fence);
                    owner
                }
                Err(LateStale) => {
                    let_go_of(reopened.workspace).await;
                    return false;
                }
            };
            let filled = install_workspace_cell(
                state,
                &mut cell,
                reopened.workspace,
                search_aggression,
                owner,
            )
            .await;
            if filled.is_err() {
                tracing::warn!(
                    root = %state.workspace.root.display(),
                    "another generation began while the tenant filled its workspace's cell; \
                     asking again"
                );
                return false;
            }
            state
                .workspace
                .reopen_owed
                .store(false, std::sync::atomic::Ordering::SeqCst);
            tracing::info!(
                root = %state.workspace.root.display(),
                "reopened the workspace a reset or an import could not"
            );
            true
        }
        Err(chan_workspace::ChanError::WorkspaceNotRegistered(_)) => {
            state
                .workspace
                .reopen_owed
                .store(false, std::sync::atomic::Ordering::SeqCst);
            true
        }
        Err(error) => {
            tracing::warn!(
                root = %state.workspace.root.display(),
                %error,
                "the workspace a reset or an import let go is still not reopened; asking again"
            );
            false
        }
    }
}

/// Run `work`, filesystem work that waits on no path lock, freeze, cell or
/// job another holder keeps, on the blocking pool. A job that panicked, or
/// that a stopping runtime cancelled before it ran, is an I/O error naming
/// `what`.
pub(super) async fn on_the_pool<T: Send + 'static>(
    what: &'static str,
    work: impl FnOnce() -> chan_workspace::Result<T> + Send + 'static,
) -> chan_workspace::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| chan_workspace::ChanError::Io(format!("{what}: {error}")))?
}

/// Take a route's cell apart for its swap: the indexer told to stop, the
/// watcher and the cell's own clones let go on the blocking pool (the
/// watcher's drop joins its thread, which may be in the filesystem), and
/// one strong reference kept for the drain to count against.
pub(super) async fn let_the_cell_go(cell: WorkspaceCell) -> Arc<Workspace> {
    // Nudge the rebuild to bail at its next per-file check so a long
    // cold-boot reindex doesn't pin the workspace past the deadline.
    cell.indexer.cancel();
    let workspace = cell.workspace.clone();
    let _ = tokio::task::spawn_blocking(move || drop(cell)).await;
    workspace
}

/// Whether every other strong reference to `workspace` (in-flight handlers
/// and MCP tool bodies, the dropped indexer's detached tasks) went within
/// `bound`, looked at again every 25 ms without a thread.
pub(super) async fn drained(workspace: &Arc<Workspace>, bound: Duration) -> bool {
    let deadline = Instant::now() + bound;
    while Arc::strong_count(workspace) > 1 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Arc::strong_count(workspace) == 1
}

/// Drop a route's reference to the workspace it let go on the blocking pool:
/// when it is the last, the workspace's drop joins its workers and releases
/// its writer lock there.
pub(super) async fn let_go_of(workspace: Arc<Workspace>) {
    let _ = tokio::task::spawn_blocking(move || drop(workspace)).await;
}

/// How often a route looks again for the workspace it let go.
const RELEASE_POLL: Duration = Duration::from_millis(2);

/// One of a reset's or an import's four waits for the workspace it lets go.
#[cfg(all(test, unix))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RouteWait {
    /// For in-flight clones to drain.
    Drain,
    /// For the workspace's last owner.
    Owners,
    /// For its writer lock.
    Lock,
    /// For a reopen refused over that lock.
    Reopen,
}

/// The bounds a test sets on a reset's or an import's four waits for one
/// workspace; `None` keeps the bound the route passes. A test that waits
/// one of them out keeps it and lengthens the others past any host's cost,
/// so its outcome reads which wait ran out, never how fast the host ran
/// the others.
#[cfg(all(test, unix))]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct TestWaitBounds {
    pub(super) drain: Option<Duration>,
    pub(super) owners: Option<Duration>,
    pub(super) lock: Option<Duration>,
    pub(super) reopen: Option<Duration>,
}

#[cfg(all(test, unix))]
impl TestWaitBounds {
    fn of(&self, wait: RouteWait) -> Option<Duration> {
        match wait {
            RouteWait::Drain => self.drain,
            RouteWait::Owners => self.owners,
            RouteWait::Lock => self.lock,
            RouteWait::Reopen => self.reopen,
        }
    }
}

/// A test's bounds for one workspace's waits, and the bound the route
/// passed for each wait it made, in order. A lengthened wait no longer runs
/// at the route's bound, so the record is what keeps that bound under test.
#[cfg(all(test, unix))]
struct TestWaits {
    bounds: TestWaitBounds,
    passed: Vec<(RouteWait, Duration)>,
}

#[cfg(all(test, unix))]
static TEST_WAITS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, TestWaits>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Set the bounds of the waits a reset or an import makes for the workspace
/// whose writer lock is `lock_dir`.
#[cfg(all(test, unix))]
pub(super) fn set_test_wait_bounds(lock_dir: &Path, bounds: TestWaitBounds) {
    let waits = TestWaits {
        bounds,
        passed: Vec::new(),
    };
    assert!(TEST_WAITS
        .lock()
        .unwrap()
        .insert(lock_dir.to_path_buf(), waits)
        .is_none());
}

/// The bound `wait` over `lock_dir` runs at: the test's, or the route's own
/// `bound` when the test set none or kept that one. Records `bound` when
/// the test set bounds for `lock_dir`.
#[cfg(all(test, unix))]
pub(super) fn test_wait_bound(lock_dir: &Path, wait: RouteWait, bound: Duration) -> Duration {
    let mut waits = TEST_WAITS.lock().unwrap();
    let Some(waits) = waits.get_mut(lock_dir) else {
        return bound;
    };
    waits.passed.push((wait, bound));
    waits.bounds.of(wait).unwrap_or(bound)
}

/// The bound the route passed for each wait it made over `lock_dir`, in
/// the order it made them.
#[cfg(all(test, unix))]
pub(super) fn test_waits_passed(lock_dir: &Path) -> Vec<(RouteWait, Duration)> {
    TEST_WAITS
        .lock()
        .unwrap()
        .get(lock_dir)
        .map(|waits| waits.passed.clone())
        .unwrap_or_default()
}

#[cfg(all(test, unix))]
type TestHook = Box<dyn FnOnce() + Send>;

#[cfg(all(test, unix))]
static TEST_LOCK_WAIT_HOOKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, TestHook>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Hooks run at a reopen's first refusal over a held writer lock, keyed by
/// that lock's directory. A map of their own: the wait for the lock takes
/// its hook at its first look, before the route's operation is refused.
#[cfg(all(test, unix))]
static TEST_REOPEN_REFUSED_HOOKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, TestHook>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(all(test, unix))]
pub(super) fn on_test_lock_wait(lock_dir: &Path, hook: impl FnOnce() + Send + 'static) {
    assert!(TEST_LOCK_WAIT_HOOKS
        .lock()
        .unwrap()
        .insert(lock_dir.to_path_buf(), Box::new(hook))
        .is_none());
}

#[cfg(all(test, unix))]
pub(super) fn on_test_reopen_refused(lock_dir: &Path, hook: impl FnOnce() + Send + 'static) {
    assert!(TEST_REOPEN_REFUSED_HOOKS
        .lock()
        .unwrap()
        .insert(lock_dir.to_path_buf(), Box::new(hook))
        .is_none());
}

/// How often a route asks again for a workspace whose lock is still held.
const REOPEN_POLL: Duration = Duration::from_millis(25);

/// Wait, once a route has dropped its own reference, until the workspace is
/// let go: no strong reference left and its writer lock free, the two facts
/// the host's teardown waits for before it answers.
///
/// A route counts its reference down to one before it drops it, but the count
/// does not see a weak reference, and an owner that upgrades one between the
/// count and the drop becomes the workspace's last owner. The workspace and
/// its lock then go when that owner lets go, on its thread, and until then
/// chan-workspace refuses a reset or an import as a workspace still open in
/// this process.
///
/// The wait has two bounds of `bound` each. The first is for that owner. The
/// second starts when no owner is left: the workspace's drop is then under
/// way on its last owner's thread, and it releases the lock last, after it
/// has joined the recovery worker and closed the index.
///
/// What the wait ended on is the caller's to act on: see [`Release`]. It
/// waits without a thread: the owner it waits for may be a job queued for
/// the blocking pool. Each look at the lock asks the filesystem on the pool.
pub(super) async fn held_past_release(
    released: &Weak<Workspace>,
    lock_dir: &Path,
    bound: Duration,
) -> Release {
    let (owners_bound, lock_bound) = (bound, bound);
    #[cfg(all(test, unix))]
    let (owners_bound, lock_bound) = (
        test_wait_bound(lock_dir, RouteWait::Owners, owners_bound),
        test_wait_bound(lock_dir, RouteWait::Lock, lock_bound),
    );
    let owners_deadline = Instant::now() + owners_bound;
    while released.strong_count() > 0 {
        if Instant::now() >= owners_deadline {
            // An owner that lets go between the count and this upgrade leaves
            // nothing to put back, and its drop is under way.
            if let Some(workspace) = released.upgrade() {
                return Release::Held(workspace);
            }
            break;
        }
        tokio::time::sleep(RELEASE_POLL).await;
    }
    let lock_deadline = Instant::now() + lock_bound;
    while !lock_is_free(lock_dir).await {
        #[cfg(all(test, unix))]
        {
            let hook = TEST_LOCK_WAIT_HOOKS.lock().unwrap().remove(lock_dir);
            if let Some(hook) = hook {
                hook();
            }
        }
        if Instant::now() >= lock_deadline {
            return Release::LockNotFreed;
        }
        tokio::time::sleep(RELEASE_POLL).await;
    }
    Release::LetGo
}

/// Whether the writer lock in `lock_dir` is free, asked on the blocking
/// pool: the look takes and lets go of the lock's file. A look that did not
/// return reads as held.
async fn lock_is_free(lock_dir: &Path) -> bool {
    let lock_dir = lock_dir.to_path_buf();
    tokio::task::spawn_blocking(move || chan_workspace::lock::is_free(&lock_dir))
        .await
        .unwrap_or(false)
}

/// What [`held_past_release`] ended on.
pub(super) enum Release {
    /// No owner is left and the writer lock was seen free. A lock that
    /// chan-workspace then refuses the caller over was taken since, by
    /// another process.
    LetGo,
    /// An owner still holds the workspace at the end of the first bound. The
    /// caller puts it back in its cell and answers busy.
    Held(Arc<Workspace>),
    /// No owner is left and the wait gave up on the writer lock at the end
    /// of the second bound: the drop this process started still holds it.
    /// The caller's own call to chan-workspace is then refused over it, and
    /// the answer to that refusal is busy.
    LockNotFreed,
}

/// True for chan-workspace's two refusals of a root whose writer lock is
/// held. The drop of a workspace this process let go answers the first while
/// the lock's record still names this process, and the second once the drop
/// has cleared the record and not yet closed the lock. Another process that
/// holds the lock answers the second too, so a caller reads a refusal as its
/// own late release only after [`Release::LockNotFreed`].
pub(super) fn lock_still_held(error: &chan_workspace::ChanError) -> bool {
    matches!(
        error,
        chan_workspace::ChanError::WorkspaceAlreadyOpen
            | chan_workspace::ChanError::WorkspaceLocked
    )
}

/// A workspace reopened for a route's cell, with the first failure of a
/// reopen that a retry recovered from. A refusal over a held lock is a wait
/// and is not such a failure.
pub(super) struct Reopened {
    pub(super) workspace: Arc<Workspace>,
    pub(super) recovered_from: Option<chan_workspace::ChanError>,
}

/// Reopen the workspace a route let go, as restoration work for its cell: a
/// cell left empty reads as a missing workspace to every later request. That
/// is what an `Err` from here leaves: the route returns it with its cell
/// empty, since no workspace is left to put back.
///
/// A reopen refused because the writer lock is held is asked again until
/// `bound` has passed, whoever holds the lock: the drop of the workspace the
/// route let go, which releases it last, or another process that took it
/// since. The cell is filled only by a reopen that succeeds, so such a
/// refusal is a wait, and it is not reported once a reopen succeeds: the
/// route's answer rests on its operation and on what its wait for the
/// release ended on. Any other failure is retried once and kept for the
/// caller's answer when the retry recovers.
///
/// `lock_dir` is the lock directory of the workspace the route let go, by
/// which a test observes the reopen's refusal over that lock. Each reopen is
/// `open`'s job on the blocking pool; the waits between them take no thread.
pub(super) async fn reopen_released<F, Opened>(
    bound: Duration,
    #[cfg_attr(not(all(test, unix)), allow(unused_variables))] lock_dir: &Path,
    mut open: F,
) -> chan_workspace::Result<Reopened>
where
    F: FnMut() -> Opened,
    Opened: std::future::Future<Output = chan_workspace::Result<Arc<Workspace>>>,
{
    #[cfg(all(test, unix))]
    let bound = test_wait_bound(lock_dir, RouteWait::Reopen, bound);
    let deadline = Instant::now() + bound;
    let mut recovered_from = None;
    loop {
        match open().await {
            Ok(workspace) => {
                return Ok(Reopened {
                    workspace,
                    recovered_from,
                })
            }
            Err(error) if lock_still_held(&error) => {
                #[cfg(all(test, unix))]
                {
                    let hook = TEST_REOPEN_REFUSED_HOOKS.lock().unwrap().remove(lock_dir);
                    if let Some(hook) = hook {
                        hook();
                    }
                }
                if Instant::now() >= deadline {
                    return Err(error);
                }
                tokio::time::sleep(REOPEN_POLL).await;
            }
            Err(error) => {
                if recovered_from.is_some() {
                    return Err(error);
                }
                recovered_from = Some(error);
            }
        }
    }
}

#[cfg(all(test, unix))]
struct TestSessionCloseGate {
    entered: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

/// How long a session-close test gate holds when its test does not let it
/// go. Every test lets its gate go once it has seen what the gate holds, so
/// a green run never waits this out; it ends a run whose test is stuck
/// behind the route, red and not hung. A test reads that the gate ran out
/// by itself from its release sender, whose receiver is gone by then.
#[cfg(all(test, unix))]
const TEST_SESSION_CLOSE_GATE_GUARD: Duration = Duration::from_secs(60);

#[cfg(all(test, unix))]
static TEST_SESSION_CLOSE_GATES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, TestSessionCloseGate>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(all(test, unix))]
pub(crate) fn install_test_session_close_gate(
    root: &Path,
    entered: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
) {
    let root = std::fs::canonicalize(root).unwrap();
    assert!(TEST_SESSION_CLOSE_GATES
        .lock()
        .unwrap()
        .insert(root, TestSessionCloseGate { entered, release })
        .is_none());
}

/// When a stand-in for another process that took the workspace's writer lock
/// lets it go, counted from a route's asks for its workspace at its reopen.
#[cfg(all(test, unix))]
#[derive(Clone, Copy)]
pub(super) enum LetsGo {
    /// As the route asks the given time. At the first the lock is free
    /// before the route reopens. A later ask is reached only by a route that
    /// waits at its reopen for the lock, since every ask before it is
    /// refused over that lock.
    AtOpen(usize),
    /// Three of the route's bounds after it first asked, so a reopen that
    /// has no bound ends too.
    PastTheBound,
}

#[cfg(all(test, unix))]
impl LetsGo {
    /// Whether the other process lets go at the route's `ask`th ask for its
    /// workspace, `since_first` after the first of them, beside a reopen
    /// whose bound is `bound`.
    pub(super) fn at(self, ask: usize, since_first: Duration, bound: Duration) -> bool {
        match self {
            LetsGo::AtOpen(open) => ask >= open,
            LetsGo::PastTheBound => since_first >= bound * 3,
        }
    }
}

/// Hold `root`'s writer lock the way another process does: the lock is taken
/// and its record names a live process that is not this one, so chan-workspace
/// refuses this process as it refuses any other and never as the lock's owner.
#[cfg(all(test, unix))]
pub(super) fn another_processes_lock(
    library: &chan_workspace::Library,
    root: &Path,
) -> chan_workspace::lock::WorkspaceLock {
    let paths = library
        .workspace_paths_for(root)
        .expect("a registered workspace");
    let lock =
        chan_workspace::lock::WorkspaceLock::acquire(&paths.lock, root).expect("a free lock");
    let record = chan_workspace::lock::LockRecord {
        // Process 1 is alive on every unix and is never this process.
        pid: 1,
        path: std::fs::canonicalize(root)
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        started_at: "2000-01-01T00:00:00Z".to_string(),
    };
    std::fs::write(
        paths.lock.join("writer.lock"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    lock
}

/// Refuses every push to the tenant's documents and drawings while it lives,
/// and every classic write their sessions would take: a share of both
/// registries' freezes, held for a storage reset's or a metadata import's
/// span and by a removal's or a turn-off's hold on the editors. With the
/// cell's write guard, which keeps out every HTTP write that has not taken
/// its workspace yet and the flusher and reconciler, nothing changes a
/// session between the closing flush and the close. One holder's end lets
/// go of its own share only, so overlapping holders never thaw each other.
/// A refused push closes its socket with the `resetting` reason, and a
/// refused classic write answers 503 with `Retry-After`, which a page takes
/// as transient: it keeps its text and sends it again once it can.
pub(crate) struct EditorFreeze {
    _documents: FreezeHold,
    _drawings: FreezeHold,
}

impl EditorFreeze {
    pub(crate) fn new(state: &AppState) -> Self {
        Self {
            _documents: state.workspace.docs.freeze(),
            _drawings: state.workspace.scenes.freeze(),
        }
    }
}

/// What a route's close keeps open when text is not on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Keep {
    /// Nothing: every session closes, and a record keeps what a session
    /// could not write for the next open (a workspace-mode reset).
    Nothing,
    /// Every session, while one holds text its closing flush cannot write
    /// (an import).
    Unwritten,
    /// Every session, while one holds text its closing flush cannot write,
    /// the record store holds text no session does or cannot be read, or a
    /// draft holds text (an Everything reset, which wipes the store and the
    /// drafts). What the store holds is loaded first, so the flush writes
    /// what it can; a record whose file is gone is left for the refusal's
    /// reopen, which keeps it as a draft the person is told of, rather than
    /// made a draft the wipe would take.
    UnwrittenAndRecords,
}

/// Run only after the old workspace has drained, while its cell write guard
/// still excludes new handlers. The flush futures use the retained workspace
/// directly and never read the cell; their record and file writes are leaf
/// jobs of the blocking pool, which no caller holds a thread of meanwhile.
/// The sessions stay closed when the caller then answers busy, whether
/// [`held_past_release`] found the workspace still held or chan-workspace
/// refused the operation over a lock still held.
///
/// Unless `keep` is [`Keep::Nothing`], the closing flush runs with every
/// session still open, and text not on disk closes nothing: every session
/// stays in its registry and every terminal open, and the paths of that text
/// are returned for the caller to refuse on. Past that, the paths returned
/// are those whose text the close could not write.
///
/// Each session's record step, flush and close is admitted to its path as
/// lifecycle work, through the gate the caller's first root fence closed,
/// one session at a time; the passes take no lease across one another, and
/// none reads the cell. Each is admitted in the generation `owner`, the one
/// that first root fence began. A session whose path is not admitted in time
/// is left as it is, its text and its record with it, and the close is not
/// complete ([`Busy`]): a record pass that met one writes no file after it,
/// a close that met one closes no terminal, and the caller restores the
/// cell, opens the gate again and answers busy.
pub(super) async fn close_workspace_sessions(
    state: &AppState,
    workspace: &Arc<Workspace>,
    reason: &'static str,
    keep: Keep,
    owner: u64,
) -> Result<Unsettled, Busy> {
    #[cfg(all(test, unix))]
    {
        let gate = TEST_SESSION_CLOSE_GATES
            .lock()
            .unwrap()
            .remove(workspace.root());
        if let Some(gate) = gate {
            gate.entered.send(()).unwrap();
            tokio::task::spawn_blocking(move || {
                gate.release.recv_timeout(TEST_SESSION_CLOSE_GATE_GUARD)
            })
            .await
            .unwrap()
            .expect("session-close test gate was not released");
        }
    }
    if keep == Keep::UnwrittenAndRecords {
        // A record the opens left (a file they could not look at, one left
        // since) becomes a session the flush below writes, if it can.
        crate::path_gate::session::load_recoveries_with(
            &state.workspace,
            workspace,
            GoneFiles::Leave,
            owner,
        )
        .await;
    }
    if !record_every_session(state, workspace, owner)
        .await
        .is_empty()
    {
        return Err(Busy);
    }
    if keep != Keep::Nothing {
        let (paths, busy) = flush_workspace_sessions(state, workspace, owner).await;
        if !busy.is_empty() {
            return Err(Busy);
        }
        let mut unwritten = Unsettled {
            paths,
            ..Unsettled::default()
        };
        if keep == Keep::UnwrittenAndRecords {
            let looked_at = Arc::clone(workspace);
            let (records, drafts) = tokio::task::spawn_blocking(move || {
                (
                    unsettled_records(&looked_at),
                    chan_workspace::sidecar_store::drafts_holding_text(&looked_at.paths().drafts),
                )
            })
            .await
            .unwrap_or_else(|error| {
                // A look that did not return read nothing: the whole store
                // refuses, as one that cannot be opened does.
                tracing::warn!(%error, "looking at the record store and the drafts failed");
                let unread = Unsettled {
                    paths: vec!["./".to_string()],
                    ..Unsettled::default()
                };
                (unread, Vec::new())
            });
            unwritten.extend(records);
            unwritten.drafts = drafts;
        }
        if !unwritten.is_empty() {
            return Ok(unwritten);
        }
    }
    let ((documents, documents_busy), (drawings, drawings_busy)) = (
        state
            .workspace
            .docs
            .close_all_admitted(reason, Some(workspace), &state.self_writes, owner)
            .await,
        state
            .workspace
            .scenes
            .close_all_admitted(reason, Some(workspace), &state.self_writes, owner)
            .await,
    );
    // A close refused busy closes no terminal: the caller restores the cell
    // and the tenant goes on as it was.
    if !(documents_busy.is_empty() && drawings_busy.is_empty()) {
        return Err(Busy);
    }
    let terminals = Arc::clone(&state.terminal_sessions);
    let _ = tokio::task::spawn_blocking(move || terminals.close_all(CloseReason::Workspace)).await;
    let kept: Vec<&String> = documents.kept.iter().chain(&drawings.kept).collect();
    if !kept.is_empty() {
        tracing::warn!(
            ?kept,
            reason,
            "the close kept open sessions whose text reached neither its file nor its record"
        );
    }
    let mut unsettled = Unsettled {
        paths: documents.unwritten,
        ..Unsettled::default()
    };
    unsettled.paths.extend(drawings.unwritten);
    unsettled.paths.extend(documents.kept);
    unsettled.paths.extend(drawings.kept);
    unsettled.paths.sort();
    unsettled.paths.dedup();
    Ok(unsettled)
}

/// How long a hold on the editors waits for the workspace's cell, which a
/// reset or an import holds for its whole swap, before it gives its share
/// of the freeze back: the close's hop budget, by which the close has
/// answered anyway.
const HOLD_CELL_WAIT: std::time::Duration = chan_library::host::REMOVAL_HOP_TIMEOUT;

/// A tenant's one hold on its editors in flight
/// ([`AppState::editor_hold_in_flight`]), claimed without waiting and let go
/// as it drops, once the hold's work has ended.
pub(crate) struct HoldClaim(Arc<AppState>);

impl HoldClaim {
    /// Claim `state`'s hold, or `None` while another is in flight.
    pub(crate) fn take(state: &Arc<AppState>) -> Option<Self> {
        state
            .editor_hold_in_flight
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .ok()?;
        Some(Self(Arc::clone(state)))
    }
}

impl Drop for HoldClaim {
    fn drop(&mut self) {
        self.0
            .editor_hold_in_flight
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The tenant's side of a hold on a mounted workspace's editors before a
/// removal or a turn-off closes it
/// (`chan_library::WorkspaceCellHandle::hold_editors`): freeze them, then,
/// with the cell's write guard held so no HTTP write, flusher or reconciler
/// changes a session meanwhile, write the record of every document and
/// every drawing, and only then flush every session of both kinds, with
/// every session open. Answers the freeze, which the caller keeps through
/// its close or drops to thaw, beside the paths whose text reached neither
/// its file nor its record. The cell is waited for within
/// [`HOLD_CELL_WAIT`]: one another operation (a reset, an import) holds past
/// it answers `EditorsStillWriting`, with this hold's share of the freeze let
/// go. Once the cell is taken, the freeze and the cell's guard last as long
/// as the writes do: on a root that stopped answering, until it answers.
///
/// Every wait here, for the cell and for each session's locks and writes,
/// is made without a thread of the blocking pool; each write is a leaf job
/// of the pool. So however many tenants hold at once, the writes they ask
/// of the pool find its threads.
pub(crate) async fn hold_editors(
    state: Arc<AppState>,
) -> Result<(EditorFreeze, Vec<String>), chan_library::Error> {
    let freeze = EditorFreeze::new(&state);
    let Ok(cell) = tokio::time::timeout(
        HOLD_CELL_WAIT,
        Arc::clone(&state.workspace.cell).write_owned(),
    )
    .await
    else {
        return Err(chan_library::Error::EditorsStillWriting);
    };
    let workspace = cell.as_ref().map(|cell| Arc::clone(&cell.workspace));
    // The hold begins no generation: its passes are admitted in the one the
    // gate is in now, read under the cell's write guard, which keeps every
    // root fence out until the hold lets it go.
    let expected = state.workspace.gate.generation();
    // The hold is a top-level operation of the path gate's checks, whose
    // every session's part is admitted as lifecycle work. A record step not
    // admitted in time is the flush pass's to take, which names its path
    // where it is not admitted either.
    let mut unrecorded = crate::path_gate::top_level(async {
        if let Some(workspace) = &workspace {
            record_every_session(&state, workspace, expected).await;
        }
        let mut unrecorded = state
            .workspace
            .docs
            .flush_and_record_all(workspace.as_ref(), &state.self_writes, expected)
            .await;
        unrecorded.extend(
            state
                .workspace
                .scenes
                .flush_and_record_all(workspace.as_ref(), &state.self_writes, expected)
                .await,
        );
        unrecorded
    })
    .await;
    unrecorded.sort();
    drop(cell);
    Ok((freeze, unrecorded))
}

/// Write or remove the record of every document and every drawing session
/// for its state now, both kinds before either is flushed to the workspace,
/// so a file write that stalls keeps no session of either kind from its
/// record, each admitted in the generation `expected`. Answers the paths
/// whose record step was not admitted, their records as they were.
async fn record_every_session(
    state: &AppState,
    workspace: &Arc<Workspace>,
    expected: u64,
) -> Vec<String> {
    let mut busy = state
        .workspace
        .docs
        .record_all_in(workspace, expected)
        .await;
    busy.extend(
        state
            .workspace
            .scenes
            .record_all_in(workspace, expected)
            .await,
    );
    busy
}

/// What the record store holds that no file does, or cannot be read,
/// documents and drawings
/// ([`recovery::unsettled`](crate::path_gate::doc_sessions::recovery::unsettled)).
fn unsettled_records(workspace: &Workspace) -> Unsettled {
    use crate::path_gate::doc_sessions::recovery::{unsettled, RecoveryKind};
    let mut found = unsettled(workspace, RecoveryKind::Document);
    found.extend(unsettled(workspace, RecoveryKind::Scene));
    found
}

/// Flush every document and drawing session of `workspace`, closing none,
/// each admitted in the generation `expected`, and return the paths whose
/// text is still not on disk, beside those whose flush was not admitted.
async fn flush_workspace_sessions(
    state: &AppState,
    workspace: &Arc<Workspace>,
    expected: u64,
) -> (Vec<String>, Vec<String>) {
    let (mut unwritten, mut busy) = state
        .workspace
        .docs
        .flush_all_admitted(workspace, &state.self_writes, expected)
        .await;
    let (drawings, drawings_busy) = state
        .workspace
        .scenes
        .flush_all_admitted(workspace, &state.self_writes, expected)
        .await;
    unwritten.extend(drawings);
    busy.extend(drawings_busy);
    (unwritten, busy)
}

/// A route's close of a stopped tenant's editors, as its flushers would
/// close them: both registries frozen and the record of every session of
/// both kinds written before either kind is written to its file, then both
/// kinds closed at once, a page told of text that reached neither, and told
/// `closed` only when the stop is a close. Each session's part is admitted
/// in the generation `owner`, the one the fill is admitted in.
async fn close_editors_at_shutdown(state: &AppState, workspace: &Arc<Workspace>, owner: u64) {
    let _frozen = EditorFreeze::new(state);
    // A record step not admitted in time leaves its session to the close. One
    // the close is not admitted to either is left as it is and named nowhere,
    // and each of its sockets tells its page, at the end of its shutdown
    // grace, what the session shows of its text.
    record_every_session(state, workspace, owner).await;
    let kind = state.tenant_stop.kind();
    // Each kind's close is an operation of its own, as each flusher's is: the
    // two run at once, each admitting its sessions' paths one at a time.
    let (documents, drawings) = futures::join!(
        crate::path_gate::top_level(state.workspace.docs.close_all_at_shutdown_in(
            Some(workspace),
            &state.self_writes,
            kind,
            owner,
        )),
        crate::path_gate::top_level(state.workspace.scenes.close_all_at_shutdown_in(
            Some(workspace),
            &state.self_writes,
            kind,
            owner,
        )),
    );
    let lost: Vec<&String> = documents.lost.iter().chain(&drawings.lost).collect();
    if !lost.is_empty() {
        tracing::warn!(
            ?lost,
            "at a stop, text reached neither its file nor a recovery copy; its pages were told \
             it is lost on the server"
        );
    }
}

pub(super) fn workspace_search_aggression(
    state: &AppState,
) -> Result<SearchAggression, WorkspaceCellInstallError> {
    state
        .server_config
        .lock()
        .map(|config| config.search.aggression)
        .map_err(|_| WorkspaceCellInstallError::Poisoned("server config lock"))
}

/// The root fence that fills a cell and opens the gate, tried again on a busy
/// answer until it is had: the cell must be filled, and while the gate is
/// closed only lifecycle work holds the tree, which ends. Asked for the
/// generation `expected`, its owner's, it answers [`LateStale`] at once
/// where the gate has left it: a generation begun since the owner's own is
/// never waited out. The owed ask's own first fence asks for none.
async fn reopening_fence(
    gate: &Arc<PathGate>,
    expected: Option<u64>,
) -> Result<RootFence, LateStale> {
    loop {
        match crate::path_gate::entry(gate.fence(expected, None)).await {
            Ok(fence) => return Ok(fence),
            Err(FenceRefused::Busy) => tracing::warn!(
                "the root fence that fills the workspace cell was not had in time; trying again"
            ),
            Err(FenceRefused::Stale) => return Err(LateStale),
        }
    }
}

/// A fill of the cell that found the gate past its owner's generation, after
/// the owner's first root fence closed the gate and the owner let its
/// workspace go: the fill put nothing in the cell, left the gate closed and
/// let go of what it started. Only a root fence begins a generation, and the
/// owner holds the cell's write guard from its fence to its fill, so no
/// production path reaches this; it answers an invariant broken after the
/// swap began, never a busy one.
#[derive(Debug)]
pub(super) struct LateStale;

/// Fields drop in declaration order. Release the cell before notifying the
/// recovery worker, which takes a nonblocking snapshot on its first pass.
pub(super) struct CellWriter {
    pub(super) slot: tokio::sync::OwnedRwLockWriteGuard<Option<WorkspaceCell>>,
    wake: Option<crate::path_gate::moves::recovery::WakeOnDrop>,
}

impl CellWriter {
    pub(super) async fn lock(tenant: &TenantWorkspace) -> Self {
        Self {
            slot: Arc::clone(&tenant.cell).write_owned().await,
            wake: None,
        }
    }
}

/// Fill the cell with `workspace`, whose recovery records are loaded into the
/// registries first, and stand in for the flushers of a tenant told to stop:
/// every fill a route makes, its swap's end, its busy restore and the restore
/// after a refusal, and the tenant's own later ask for a workspace a swap
/// could not reopen.
///
/// The records are loaded as lifecycle work and the watcher and indexer
/// started, then the cell is filled and the path gate opened to ordinary
/// work in one root fence ([`reopening_fence`]). Every reinstall of a cell a
/// reset or an import let go, and every fill after one, so opens the gate
/// that swap's first fence closed. The load, and the close at a stop, are
/// admitted in the generation `owner`: the one its owner's first root fence
/// began, the swap's or the owed ask's own.
///
/// A gate that has left `owner` ([`LateStale`]) is judged before and after
/// the load, before anything is started, and again at the reopening fence:
/// the fill then puts nothing in the cell and opens nothing, the watcher
/// and the indexer it started are let go as a swap lets its cell go, the
/// workspace is let go, and the stop's close does not run.
///
/// A flusher told to stop closes the sessions once it can read the cell, but
/// the tenant's task owner aborts a flusher that has not ended by the end of
/// its shutdown grace, and a swap or a hold that begins as the stop lands, or
/// after it, can last past that. So at a stop the fill flushes and closes the
/// document and drawing sessions itself, those it loaded from records and
/// those a close kept included, as a stopped flusher does, and leaves the
/// terminals to the tenant's teardown.
///
/// The stop signal is read last, with the cell filled and its write guard
/// still held. A stop that lands after that read finds a cell its flushers
/// can read at their next look, with their whole grace ahead of them. The
/// signal's value is all that is read: the task owner sends it before every
/// abort it makes, so a tenant whose signal reads false has aborted nothing.
pub(super) async fn install_workspace_cell(
    state: &AppState,
    writer: &mut CellWriter,
    workspace: Arc<Workspace>,
    search_aggression: SearchAggression,
    owner: u64,
) -> Result<(), LateStale> {
    // The gate in the owner's generation, open or closed: no root fence has
    // begun another since the owner's own.
    let current = || state.workspace.current_in(owner).is_ok();
    if !current() {
        let_go_of(workspace).await;
        return Err(LateStale);
    }
    crate::path_gate::session::load_recoveries_at(&state.workspace, &workspace, owner).await;
    if !current() {
        let_go_of(workspace).await;
        return Err(LateStale);
    }
    #[cfg(test)]
    {
        let hook = TEST_CELL_FILL_HOOKS
            .lock()
            .unwrap()
            .remove(&watch_failure_key(workspace.root()));
        if let Some(hook) = hook {
            hook();
        }
    }
    let bridge = make_watch_bridge(
        &state.events_tx,
        &state.index_events_tx,
        &state.self_writes,
        &state.scope_registry,
        workspace.root().to_path_buf(),
    );
    // A watcher is an accelerator, not workspace authority. Boot already
    // serves without one when the host exhausts its watch limit; a cell swap
    // must preserve the same degraded-but-serving contract. Registering it
    // walks the workspace, and starting the indexer reads its index: both
    // are the blocking pool's.
    let index_events = state.index_events_tx.subscribe();
    let progress = make_progress_broadcast(&state.events_tx);
    let events_tx = state.events_tx.clone();
    let started = Arc::clone(&workspace);
    let (watch_handle, indexer) = tokio::task::spawn_blocking(move || {
        let watch_handle = match register_workspace_watch(&started, bridge) {
            Ok(handle) => Some(handle),
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %started.root().display(),
                    "filesystem watcher registration failed after workspace swap"
                );
                None
            }
        };
        let indexer = Arc::new(Indexer::spawn(
            Arc::clone(&started),
            index_events,
            true,
            search_aggression,
            progress,
            events_tx,
        ));
        (watch_handle, indexer)
    })
    .await
    .expect("starting the workspace's watcher and indexer");
    let cell = WorkspaceCell {
        workspace: Arc::clone(&workspace),
        watch_handle,
        indexer,
    };
    // The second root fence: the cell is filled and the gate opened to
    // ordinary work in one exclusive hold of the tree, in the generation the
    // first began.
    let Ok(fence) = reopening_fence(&state.workspace.gate, Some(owner)).await else {
        drop(let_the_cell_go(cell).await);
        let_go_of(workspace).await;
        return Err(LateStale);
    };
    *writer.slot = Some(cell);
    writer.wake = state.workspace.recovery.prepare_open(&state.workspace);
    fence.open();
    drop(fence);
    let stopped = *state.shutdown_rx.borrow();
    if stopped {
        close_editors_at_shutdown(state, &workspace, owner).await;
    }
    Ok(())
}

fn register_workspace_watch(
    workspace: &Arc<Workspace>,
    bridge: Arc<dyn WatchCallback>,
) -> chan_workspace::Result<WatchHandle> {
    #[cfg(test)]
    if take_test_watch_registration_failure(workspace.root()) {
        return Err(chan_workspace::ChanError::Io(
            "injected watcher registration failure".into(),
        ));
    }
    workspace.watch(bridge)
}

/// Roots whose next watcher registration fails, process-wide: the
/// registration runs on a thread of the blocking pool, not the test's.
#[cfg(test)]
static TEST_WATCH_REGISTRATION_FAILURES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
> = std::sync::LazyLock::new(Default::default);

/// What a test runs inside one fill of the workspace cell of a root.
#[cfg(test)]
type TestCellFillHook = Box<dyn FnOnce() + Send>;

/// Test seam: hooks keyed by root, each run once at the start of the next
/// fill of that root's workspace cell, on the thread that fills it, so that
/// what a hook does lands inside the fill.
#[cfg(test)]
static TEST_CELL_FILL_HOOKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, TestCellFillHook>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Key both ends of the injection on the canonical path.
///
/// The injecting side holds a raw `TempDir` path while the consuming side
/// asks `Workspace::root()`, which is the registry's already-canonicalized
/// `root_path`. On Linux a `/tmp` path canonicalizes to itself and the two
/// agree by accident. On macOS `/var` is a symlink to `/private/var`, so the
/// same workspace is `/var/folders/...` on one side and `/private/var/folders/...`
/// on the other, the lookup misses, no failure is injected, and a test that
/// asserts the watcher did NOT register sees a healthy handle instead.
///
/// Falling back to the input when canonicalization fails matches
/// `Library`'s own `canonical_key`: a root that cannot be resolved still has
/// to produce a stable key rather than an error.
#[cfg(test)]
fn watch_failure_key(root: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

#[cfg(test)]
pub(super) fn inject_test_watch_registration_failure(root: &Path) {
    TEST_WATCH_REGISTRATION_FAILURES
        .lock()
        .unwrap()
        .insert(watch_failure_key(root));
}

/// Run `hook` inside the next fill of the workspace cell of `root`.
#[cfg(test)]
pub(crate) fn on_test_cell_fill(root: &Path, hook: impl FnOnce() + Send + 'static) {
    TEST_CELL_FILL_HOOKS
        .lock()
        .unwrap()
        .insert(watch_failure_key(root), Box::new(hook));
}

/// A hold a test set on the next swap of one root: the signal that the swap
/// reached it, and its release.
#[cfg(test)]
type TestSwapHold = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

/// Test seam: holds keyed by root, each taken by the next reset or import
/// of that root once its request's checks have passed and before it waits
/// for the cell's write guard, so a test can start another swap first.
#[cfg(test)]
static TEST_SWAP_HOLDS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, TestSwapHold>>,
> = std::sync::LazyLock::new(Default::default);

/// Hold the next reset or import of `root` before it waits for the cell:
/// the receiver hears when the swap is held, and the sender lets it go. The
/// tests that hold a swap also hold another at its close, a hook of unix
/// tests alone.
#[cfg(all(test, unix))]
pub(super) fn test_hold_next_swap(
    root: &Path,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (reached, heard) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    TEST_SWAP_HOLDS
        .lock()
        .unwrap()
        .insert(watch_failure_key(root), (reached, released));
    (heard, release)
}

/// The hold [`test_hold_next_swap`] set on `state`'s root, taken once: say
/// it is reached, then wait until it is let go or its sender dropped.
#[cfg(test)]
pub(super) async fn test_swap_hold(state: &AppState) {
    let held = TEST_SWAP_HOLDS
        .lock()
        .unwrap()
        .remove(&watch_failure_key(&state.workspace.root));
    if let Some((reached, released)) = held {
        let _ = reached.send(());
        let _ = released.await;
    }
}

#[cfg(test)]
pub(super) fn take_test_watch_registration_failure(root: &Path) -> bool {
    TEST_WATCH_REGISTRATION_FAILURES
        .lock()
        .unwrap()
        .remove(&watch_failure_key(root))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A writer lock held with no owner left, which is what the drop of a
    /// workspace looks like from outside: its last reference is gone and
    /// its lock goes last.
    fn a_held_lock() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        chan_workspace::lock::WorkspaceLock,
    ) {
        let dir = tempfile::TempDir::new().unwrap();
        let lock_dir = dir.path().join("lock");
        let held = chan_workspace::lock::WorkspaceLock::acquire(&lock_dir, dir.path()).unwrap();
        (dir, lock_dir, held)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_wait_for_a_released_workspace_ends_only_once_its_lock_is_free() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (_dir, lock_dir, held) = a_held_lock();
        let freed = Arc::new(AtomicBool::new(false));
        let holder = std::thread::spawn({
            let freed = freed.clone();
            move || {
                std::thread::sleep(Duration::from_millis(100));
                freed.store(true, Ordering::SeqCst);
                drop(held);
            }
        });

        let release = held_past_release(&Weak::new(), &lock_dir, Duration::from_secs(30)).await;

        assert!(
            freed.load(Ordering::SeqCst),
            "the wait ended while the writer lock was still held"
        );
        assert!(matches!(release, Release::LetGo));
        holder.join().unwrap();
    }

    #[test]
    fn the_wait_for_a_released_workspace_gives_up_on_its_lock_at_its_bound() {
        let (_dir, lock_dir, held) = a_held_lock();
        let bound = Duration::from_millis(100);
        // A wait that has no bound never returns, so it runs on a thread of
        // its own and the pin gives it this long past its bound.
        let margin = Duration::from_secs(5);
        let (ended, wait_ended) = std::sync::mpsc::channel();
        let started = Instant::now();
        let waiter = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let release = runtime.block_on(held_past_release(&Weak::new(), &lock_dir, bound));
            let gave_up_on_the_lock = matches!(release, Release::LockNotFreed);
            let _ = ended.send((started.elapsed(), gave_up_on_the_lock));
        });

        let outcome = wait_ended.recv_timeout(bound + margin);
        // Free the lock, so a wait that outlasted its bound can end.
        drop(held);
        waiter.join().unwrap();

        let (waited, gave_up_on_the_lock) = outcome.unwrap_or_else(|_| {
            panic!(
                "the wait for a held lock was still going {margin:?} past its bound of {bound:?}"
            )
        });
        assert!(
            waited >= bound,
            "the wait for a held lock ended after {waited:?}, inside its bound of {bound:?}"
        );
        assert!(
            gave_up_on_the_lock,
            "the wait did not say that it gave up on a lock still held at its bound"
        );
    }

    #[cfg(unix)]
    struct ImportTestState {
        _config: tempfile::TempDir,
        _root: tempfile::TempDir,
        state: Arc<AppState>,
        archive: Vec<u8>,
    }

    /// A served workspace and an archive of its own metadata. Called inside a
    /// runtime, where the state's indexer starts its tasks.
    #[cfg(unix)]
    fn import_test_state() -> ImportTestState {
        let config = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let library = chan_workspace::Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.write_text("note.md", "hello").unwrap();
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            library,
            root.path().to_path_buf(),
            workspace,
        ));
        let exported = tempfile::TempDir::new().unwrap();
        let path = exported.path().join("metadata.tar.zst");
        state
            .workspace
            .library
            .export_metadata_archive(
                &state.workspace.root,
                &path,
                chan_workspace::MetadataExportOptions {
                    chan_version: "test".into(),
                },
            )
            .unwrap();
        let archive = std::fs::read(path).unwrap();
        ImportTestState {
            _config: config,
            _root: root,
            state,
            archive,
        }
    }

    /// Stands in for another process that takes the workspace's writer lock
    /// once the archive is imported: the route has let its workspace go and
    /// seen the lock free by then. The import's rescan reopens the
    /// workspace, which that lock refuses; an import with no rescan is done.
    #[cfg(unix)]
    struct BesideAnotherProcess {
        lock: std::sync::Mutex<Option<chan_workspace::lock::WorkspaceLock>>,
        rescans: bool,
        lets_go: LetsGo,
        open_calls: std::sync::atomic::AtomicUsize,
        first_open: std::sync::Mutex<Option<Instant>>,
        import_ended: std::sync::Mutex<Option<Instant>>,
    }

    #[cfg(unix)]
    impl BesideAnotherProcess {
        fn that_refuses_the_rescan(lets_go: LetsGo) -> Arc<Self> {
            Self::new(true, lets_go)
        }

        fn that_locks_once_the_import_is_done(lets_go: LetsGo) -> Arc<Self> {
            Self::new(false, lets_go)
        }

        fn new(rescans: bool, lets_go: LetsGo) -> Arc<Self> {
            Arc::new(Self {
                lock: std::sync::Mutex::new(None),
                rescans,
                lets_go,
                open_calls: std::sync::atomic::AtomicUsize::new(0),
                first_open: std::sync::Mutex::new(None),
                import_ended: std::sync::Mutex::new(None),
            })
        }

        async fn import(
            self: &Arc<Self>,
            state: &Arc<AppState>,
            archive: &[u8],
        ) -> Result<MetadataImportReport, MetadataImportError> {
            perform_metadata_import_with(
                state,
                archive.to_vec(),
                MetadataImportOptions {
                    rescan: self.rescans,
                    force_scm: false,
                },
                Arc::clone(self),
                state.workspace.gate.test_generation(),
            )
            .await
        }
    }

    #[cfg(unix)]
    impl ImportWorkspaceOps for BesideAnotherProcess {
        fn import_archive(
            &self,
            tenant: &TenantWorkspace,
            archive: &Path,
            options: MetadataImportOptions,
        ) -> chan_workspace::Result<MetadataImportReport> {
            let report = tenant.library.import_metadata_archive(
                &tenant.root,
                archive,
                MetadataImportOptions {
                    rescan: false,
                    ..options
                },
            )?;
            *self.lock.lock().unwrap() =
                Some(another_processes_lock(&tenant.library, &tenant.root));
            let imported = if self.rescans {
                // The rescan's own reopen, which the other process's lock refuses.
                tenant.library.open_workspace(&tenant.root).map(|_| report)
            } else {
                Ok(report)
            };
            *self.import_ended.lock().unwrap() = Some(Instant::now());
            imported
        }

        fn open_workspace(
            &self,
            tenant: &TenantWorkspace,
        ) -> chan_workspace::Result<Arc<Workspace>> {
            let open_calls = self
                .open_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            let first_open = *self
                .first_open
                .lock()
                .unwrap()
                .get_or_insert_with(Instant::now);
            let lets_go = self
                .lets_go
                .at(open_calls, first_open.elapsed(), IMPORT_DRAIN_DEADLINE);
            if lets_go {
                self.lock.lock().unwrap().take();
            }
            tenant.library.open_workspace(&tenant.root)
        }
    }

    /// The import of `archive`, as the route runs it: its answer's status
    /// and body.
    #[cfg(unix)]
    async fn import(
        state: Arc<AppState>,
        archive: Vec<u8>,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        let generation = state.workspace.gate.test_generation();
        let imported = crate::path_gate::top_level(perform_metadata_import(
            &state, archive, false, false, generation,
        ));
        let response = match imported.await {
            Ok(report) => Json(report).into_response(),
            Err(error) => err_from_metadata_import(&error),
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[cfg(unix)]
    fn open_terminal(state: &AppState) -> crate::terminal_sessions::AttachHandle {
        state
            .terminal_sessions
            .create(crate::terminal_sessions::CreateOptions {
                size: portable_pty::PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tab_name: Some("live".into()),
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap()
    }

    /// A page's push during an import, here as it reaches its close, is
    /// refused for a document and a drawing alike, as during a reset: what
    /// the closing flush finds written stays written through the close.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_push_during_an_import_is_refused() {
        let test = import_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        let board = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        workspace.write_text("live.excalidraw", board).unwrap();
        let mut doc = state
            .workspace
            .docs
            .attach(&workspace, "note.md", "window", None)
            .await
            .unwrap();
        let _doc_frames = doc.take_frames();
        let mut canvas = state
            .workspace
            .scenes
            .attach(&workspace, "live.excalidraw", "window")
            .await
            .unwrap();
        let _canvas_frames = canvas.take_frames();
        drop(workspace);
        let (entered, at_close) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        install_test_session_close_gate(&state.workspace.root, entered, released);
        let importing = tokio::spawn(import(state.clone(), test.archive.clone()));
        at_close.await.unwrap();
        let pushed = doc
            .push(
                match state.workspace.test_workspace() {
                    Ok(ref workspace) => Ok(workspace),
                    Err(e) => Err(e),
                },
                0,
                None,
                vec![crate::path_gate::doc_sessions::changes::UpdateJson {
                    client_id: "c1".into(),
                    changes: serde_json::from_value(serde_json::json!([5, [0, "Y"]])).unwrap(),
                }],
            )
            .await;
        let drawn = canvas.push(
            vec![serde_json::json!({
                "id": "x", "type": "rectangle", "version": 1, "versionNonce": 1,
                "index": "a1", "isDeleted": false,
            })],
            None,
            None,
        );
        let held = (
            doc.session().http_read_view().content,
            canvas.session().http_read_view().authority_version,
        );
        release.send(()).unwrap();
        let (status, body) = importing.await.unwrap();
        assert_eq!(
            (pushed.is_err(), drawn.is_err(), held),
            (true, true, ("hello".to_string(), 0)),
            "the pushes answered {pushed:?} and {drawn:?}"
        );
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    }

    /// Text a session holds unwritten when an import closes it (set on the
    /// session at the close, past the freeze no page's push gets through),
    /// with a closing flush that cannot write it, keeps the import from
    /// closing anything: it is refused naming the path, and the same session
    /// is in its registry with its text, the terminals open, its record on
    /// disk.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_whose_closing_flush_fails_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let test = import_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        let doc = {
            let mut doc = state
                .workspace
                .docs
                .attach(&workspace, "note.md", "window", None)
                .await
                .unwrap();
            let _ = doc.take_frames();
            doc
        };
        let terminal = open_terminal(&state);
        let file = workspace.root().join("note.md");
        let record = workspace
            .paths()
            .editor_sessions
            .join("v1/documents/note.md.json");
        drop(workspace);
        let (entered, at_close) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        install_test_session_close_gate(&state.workspace.root, entered, released);
        let importing = tokio::spawn(import(state.clone(), test.archive.clone()));
        at_close.await.unwrap();
        doc.session().apply_replace("c1", "helloY").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        release.send(()).unwrap();
        let (status, body) = importing.await.unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            (status, body["code"].clone(), body["paths"].clone()),
            (
                axum::http::StatusCode::CONFLICT,
                serde_json::json!("unsaved_documents"),
                serde_json::json!(["note.md"])
            ),
            "{body}"
        );
        let kept = state
            .workspace
            .docs
            .get("note.md")
            .expect("the session is still in its registry");
        assert_eq!(
            (
                Arc::ptr_eq(&kept, doc.session()),
                kept.http_read_view().content.as_str(),
                state
                    .terminal_sessions
                    .roster()
                    .iter()
                    .any(|entry| entry.id == terminal.id()),
                record.is_file(),
            ),
            (true, "helloY", true, true),
            "(same session, its text, terminal open, record on disk)"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_whose_rescan_meets_another_processes_lock_answers_that_lock() {
        let test = import_test_state();
        let ops = BesideAnotherProcess::that_refuses_the_rescan(LetsGo::AtOpen(1));

        let result = ops.import(&test.state, &test.archive).await;

        assert!(
            matches!(
                result,
                Err(MetadataImportError::Core(
                    chan_workspace::ChanError::WorkspaceLocked
                ))
            ),
            "an import that completed and whose rescan met another process's lock \
             must answer that lock: {:?}",
            result.as_ref().err()
        );
        test.state
            .workspace
            .test_workspace()
            .expect("the reopen after the other process let go fills the cell");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_refused_over_a_lock_let_go_inside_its_reopens_bound_fills_its_cell() {
        let test = import_test_state();
        let ops = BesideAnotherProcess::that_refuses_the_rescan(LetsGo::AtOpen(3));

        let result = ops.import(&test.state, &test.archive).await;

        assert!(
            matches!(
                result,
                Err(MetadataImportError::Core(
                    chan_workspace::ChanError::WorkspaceLocked
                ))
            ),
            "an import whose rescan met another process's lock must answer that lock: {:?}",
            result.as_ref().err()
        );
        assert!(
            test.state.workspace.test_workspace().is_ok(),
            "an import left its cell empty beside a lock that was let go inside its reopen's bound: {:?}",
            test.state.workspace.test_workspace().err()
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_done_beside_a_lock_let_go_at_its_second_reopen_answers_success() {
        let test = import_test_state();
        let ops = BesideAnotherProcess::that_locks_once_the_import_is_done(LetsGo::AtOpen(2));

        let result = ops.import(&test.state, &test.archive).await;

        assert!(
            result.is_ok(),
            "an import that was done must answer success over the workspace it reopened: {:?}",
            result.as_ref().err()
        );
        test.state
            .workspace
            .test_workspace()
            .expect("the reopen after the other process let go fills the cell");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_done_beside_a_lock_let_go_inside_its_reopens_bound_answers_success() {
        let test = import_test_state();
        let ops = BesideAnotherProcess::that_locks_once_the_import_is_done(LetsGo::AtOpen(3));

        let result = ops.import(&test.state, &test.archive).await;

        assert!(
            result.is_ok(),
            "an import that was done must answer success over the workspace it reopened: {:?}",
            result.as_ref().err()
        );
        test.state
            .workspace
            .test_workspace()
            .expect("the reopen after the other process let go fills the cell");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_beside_a_lock_held_past_its_reopens_bound_answers_that_lock_and_reopens_later(
    ) {
        let test = import_test_state();
        let ops = BesideAnotherProcess::that_refuses_the_rescan(LetsGo::PastTheBound);

        let result = ops.import(&test.state, &test.archive).await;

        // Timed from the end of the import, which the route's reopen
        // follows: the reopen starts its bound after that end, and before
        // its first ask for the workspace, a job the blocking pool may pick
        // up late. The waits the route makes before its import are no part
        // of the reopen's bound.
        let took = ops
            .import_ended
            .lock()
            .unwrap()
            .expect("the import ran")
            .elapsed();
        assert!(
            matches!(
                result,
                Err(MetadataImportError::Core(
                    chan_workspace::ChanError::WorkspaceLocked
                ))
            ),
            "an import beside a lock held past its reopen's bound must answer that lock: {:?}",
            result.as_ref().err()
        );
        assert!(
            took >= IMPORT_DRAIN_DEADLINE,
            "the import gave up on another process's lock after {took:?}, inside its \
             reopen's bound of {IMPORT_DRAIN_DEADLINE:?}"
        );
        // Until the other process lets go, a request is told to come back;
        // once it has, the tenant's own ask fills the cell.
        let meanwhile = crate::error::err_state(
            &test
                .state
                .workspace
                .test_workspace()
                .expect_err("no workspace while the other process holds the lock"),
        );
        let filled = tokio::time::timeout(IMPORT_DRAIN_DEADLINE * 10, async {
            while test.state.workspace.test_workspace().is_err() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .is_ok();
        assert_eq!(
            (
                meanwhile.status(),
                meanwhile
                    .headers()
                    .get(axum::http::header::RETRY_AFTER)
                    .is_some(),
                filled
            ),
            (axum::http::StatusCode::SERVICE_UNAVAILABLE, true, true),
            "(the answer meanwhile, Retry-After, the cell filled once the lock was let go)"
        );
    }

    /// An import's input holds an archive of one byte or more, with each
    /// flag where its request put it; an empty archive makes none.
    #[test]
    fn an_import_archive_holds_at_least_one_byte() {
        assert!(ImportArchive::new(Vec::new(), true, false).is_none());
        let archive = ImportArchive::new(vec![0], false, true).expect("one byte is an archive");
        assert_eq!(
            (archive.bytes.as_slice(), archive.rescan, archive.force_scm),
            (&[0_u8][..], false, true)
        );
    }

    /// The import's row, a row of one typed operation, through the tenant's
    /// own router over a real workspace: what a request the settings guard
    /// refuses never reaches, what a body the handler refuses leaves behind,
    /// and what an admit another tenant minted is answered. No flusher,
    /// reconciler or reaper runs on these tenants, so a tenant's admission
    /// log holds what its requests admitted and nothing else.
    mod typed_ops {
        use super::*;
        use axum::body::Body;
        use axum::http::Request;
        use serde_json::{json, Value};
        use tower::ServiceExt;

        use crate::path_gate::endpoint::PostMetadataImport;
        use crate::path_gate::http::test_support::{issued, minted_admit};
        use crate::path_gate::http::MintWitness;
        use crate::path_gate::top_level;
        use crate::path_gate::witness::AdmissionRecord;

        /// A tenant's state over one workspace holding one note, on a serve
        /// whose settings are locked or not. Called inside a runtime, where
        /// the state's indexer starts its tasks.
        fn served(
            settings_disabled: bool,
        ) -> (tempfile::TempDir, tempfile::TempDir, Arc<AppState>) {
            let config = tempfile::TempDir::new().unwrap();
            let root = tempfile::TempDir::new().unwrap();
            let library =
                chan_workspace::Library::open_at(config.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let workspace = library.open_workspace(root.path()).unwrap();
            workspace.write_text("note.md", "hello").unwrap();
            let state = Arc::new(AppState {
                settings_disabled,
                ..crate::state::test_support::workspace_app_state(
                    library,
                    root.path().to_path_buf(),
                    workspace,
                )
            });
            (config, root, state)
        }

        /// An import whose multipart body holds `parts`, each a field's
        /// name, its file name where it has one, and its content.
        fn import_request(parts: &[(&str, Option<&str>, &str)]) -> Request<Body> {
            let mut body = String::new();
            for (name, filename, content) in parts {
                body.push_str("--import\r\nContent-Disposition: form-data; name=\"");
                body.push_str(name);
                body.push('"');
                if let Some(filename) = filename {
                    body.push_str("; filename=\"");
                    body.push_str(filename);
                    body.push('"');
                }
                body.push_str("\r\n\r\n");
                body.push_str(content);
                body.push_str("\r\n");
            }
            body.push_str("--import--\r\n");
            Request::post("/api/metadata/import")
                .header("content-type", "multipart/form-data; boundary=import")
                .body(Body::from(body))
                .expect("request")
        }

        /// `request` through the tenant's whole router: the answer as the
        /// router gave it, with what the row's mint left on it.
        async fn send(state: &Arc<AppState>, request: Request<Body>) -> Response {
            crate::router(Arc::clone(state))
                .oneshot(request)
                .await
                .expect("infallible router")
        }

        /// The whole body of `response`, which is JSON.
        async fn body_json(response: Response) -> Value {
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body");
            serde_json::from_slice(&bytes).expect("a JSON answer")
        }

        /// The tenant's admission log.
        fn admissions(state: &AppState) -> Vec<AdmissionRecord> {
            state.workspace.gate.test_witness().admissions()
        }

        /// An import on a serve whose settings are locked is refused 403 by
        /// the settings guard, outside the row's mint: it is issued nothing,
        /// the cell holds the workspace it held, and the gate is open in the
        /// generation it was in with nothing admitted.
        #[tokio::test]
        async fn an_import_the_settings_guard_refuses_is_never_minted() {
            let (_config, _root, state) = served(true);
            let generation = state.workspace.gate.test_generation();
            let workspace = state
                .workspace
                .test_workspace()
                .expect("the cell holds a workspace");
            let request = import_request(&[("file", Some("metadata.tar.zst"), "an archive")]);
            let response = send(&state, request).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert_eq!(
                response.extensions().get::<MintWitness>(),
                None,
                "a request the settings guard refused reached no mint"
            );
            assert!(
                Arc::ptr_eq(
                    &workspace,
                    &state
                        .workspace
                        .test_workspace()
                        .expect("the cell holds a workspace")
                ),
                "the cell holds the workspace it held"
            );
            assert_eq!(state.workspace.gate.test_generation(), generation);
            assert!(state.workspace.gate.test_open());
            assert_eq!(admissions(&state), []);
        }

        /// An import whose body holds `parts` passed the row's mint, which
        /// issued it a ticket, and is refused 400 by the handler with
        /// `sentence` once its body is read to the end, with no swap run: the
        /// gate admitted nothing, stays open and does not leave the
        /// generation it was in, and the cell holds the workspace it held.
        async fn assert_refused_with_no_swap(parts: &[(&str, Option<&str>, &str)], sentence: &str) {
            let (_config, _root, state) = served(false);
            let generation = state.workspace.gate.test_generation();
            let workspace = state
                .workspace
                .test_workspace()
                .expect("the cell holds a workspace");
            let response = send(&state, import_request(parts)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(
                issued(&response).ticket,
                "the request held its row's ticket when its body was refused"
            );
            assert_eq!(body_json(response).await, json!({"error": sentence}));
            assert!(
                Arc::ptr_eq(
                    &workspace,
                    &state
                        .workspace
                        .test_workspace()
                        .expect("the cell holds a workspace")
                ),
                "the cell holds the workspace it held"
            );
            assert_eq!(state.workspace.gate.test_generation(), generation);
            assert!(state.workspace.gate.test_open());
            assert_eq!(admissions(&state), []);
        }

        /// An import whose body holds a flag and no `file` part is refused
        /// once its body is read to the end, and no swap runs on it.
        #[tokio::test]
        async fn an_import_with_no_file_part_admits_nothing() {
            assert_refused_with_no_swap(
                &[("rescan", None, "false")],
                "missing `file` part in multipart body",
            )
            .await;
        }

        /// An import whose `file` part holds no byte is refused once its
        /// body is read to the end, and no swap runs on it.
        #[tokio::test]
        async fn an_import_of_an_empty_archive_admits_nothing() {
            assert_refused_with_no_swap(
                &[("file", Some("metadata.tar.zst"), "")],
                "empty metadata archive",
            )
            .await;
        }

        /// The import's input, as its row's handler binds it: an archive of
        /// `state`'s own metadata, imported with no rescan.
        fn import_input(state: &AppState) -> ImportArchive {
            let exported = tempfile::TempDir::new().unwrap();
            let path = exported.path().join("metadata.tar.zst");
            state
                .workspace
                .library
                .export_metadata_archive(
                    &state.workspace.root,
                    &path,
                    chan_workspace::MetadataExportOptions {
                        chan_version: "test".into(),
                    },
                )
                .unwrap();
            ImportArchive::new(std::fs::read(path).unwrap(), false, false)
                .expect("an exported archive holds bytes")
        }

        /// Two tenants in one generation: an import's admit one minted,
        /// handed to the other's operation, is refused as an invariant
        /// broken, and neither tenant's gate leaves its generation, closes
        /// or admits anything: the cell holds the workspace it held. The
        /// tenant's own admit, minted the same way, imports the archive.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_import_admit_minted_by_another_tenant_is_refused() {
            let (_config, _root, ours) = served(false);
            let (_their_config, _their_root, theirs) = served(false);
            let generation = ours.workspace.gate.test_generation();
            assert_eq!(generation, theirs.workspace.gate.test_generation());
            let held = Arc::downgrade(
                &ours
                    .workspace
                    .test_workspace()
                    .expect("the cell holds a workspace"),
            );
            let foreign = minted_admit::<PostMetadataImport>(
                &theirs,
                "/api/metadata/import",
                import_input(&ours),
            )
            .await;
            let response = top_level(ours.workspace.op_metadata_import(&ours, foreign)).await;
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(
                body_json(response).await,
                json!({"error": "operation identity mismatch"})
            );
            for (name, state) in [("ours", &ours), ("theirs", &theirs)] {
                assert_eq!(state.workspace.gate.test_generation(), generation, "{name}");
                assert!(state.workspace.gate.test_open(), "{name}");
                assert_eq!(admissions(state), [], "{name}");
            }
            assert!(
                held.upgrade().is_some_and(|workspace| Arc::ptr_eq(
                    &workspace,
                    &ours
                        .workspace
                        .test_workspace()
                        .expect("the cell holds a workspace")
                )),
                "the cell holds the workspace it held"
            );

            let own = minted_admit::<PostMetadataImport>(
                &ours,
                "/api/metadata/import",
                import_input(&ours),
            )
            .await;
            let response = top_level(ours.workspace.op_metadata_import(&ours, own)).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(ours.workspace.gate.test_generation(), generation + 1);
            assert!(ours.workspace.gate.test_open());
            assert_eq!(theirs.workspace.gate.test_generation(), generation);
        }
    }
}

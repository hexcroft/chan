//! POST /api/storage/reset.
//!
//! Drops the workspace's writer lock by replacing the active WorkspaceCell,
//! runs chan-workspace's `Library::reset_workspace` (which acquires the
//! per-workspace flock to verify exclusive access), then reopens the
//! workspace and re-attaches the watcher in a fresh cell. The frontend
//! reloads the window after a successful reset, so any in-flight
//! handler clones of the old `Arc<Workspace>` drain naturally.

use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
use axum::extract::State;
use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chan_workspace::{ResetMode, ResetReport, SearchAggression, Workspace};
use serde::{Deserialize, Serialize};

use crate::error::{err, err_from, err_state};
use crate::extract::Json;
use crate::path_gate::collab_sessions::RecoveryNotice;
use crate::path_gate::doc_sessions::recovery::Unsettled;
use crate::path_gate::op::{Admit, Admitted, StorageReset};
#[cfg(test)]
use crate::path_gate::Row;
use crate::path_gate::{TenantWorkspace, WorkspaceCell};
use crate::routes::metadata::{unsaved_text_refusal, KeptDraft, UNSETTLED_WHY};
use crate::state::AppState;

use super::metadata::{
    close_workspace_sessions, drained, held_past_release, install_workspace_cell, let_go_of,
    let_the_cell_go, lock_still_held, on_the_pool, owe_a_reopen, owe_the_workspace,
    reopen_released, workspace_search_aggression, EditorFreeze, Keep, LateStale, Release, Reopen,
    WorkspaceCellInstallError,
};

/// Body of `POST /api/storage/reset`. Two modes mirror the chan-
/// core enum; the JSON tag is lowercased for the frontend's
/// `ResetMode` type.
#[derive(Deserialize)]
pub struct ResetBody {
    mode: ResetModeView,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ResetModeView {
    /// Map -> chan-workspace ResetMode::State (keep the registry entry).
    Workspace,
    /// Map -> chan-workspace ResetMode::Everything.
    Everything,
}

impl From<ResetModeView> for ResetMode {
    fn from(m: ResetModeView) -> Self {
        match m {
            ResetModeView::Workspace => ResetMode::State,
            ResetModeView::Everything => ResetMode::Everything,
        }
    }
}

#[derive(Serialize)]
struct ResetResponse {
    removed_entries: usize,
}

/// The bound of each of the reset path's four waits, which it makes one
/// after another under the cell's write guard: for outstanding
/// `Arc<Workspace>` clones (in-flight handlers and MCP tool bodies, the
/// dropped indexer's detached tokio tasks) to drop, for the workspace's last
/// owner once the route has dropped its own reference, for the writer lock
/// that owner's drop releases, and for a reopen refused over the writer
/// lock, which that drop or another process holds.
/// Editor-side I/O is fast (markdown reads / writes), so the first wait
/// ends in milliseconds and the other three find nothing to wait for; each
/// lasts its whole bound only while its own rare state does, twenty seconds
/// in the worst case.
#[cfg(not(test))]
const RESET_DRAIN_DEADLINE: Duration = Duration::from_secs(5);
// Under test, 2 s: every test that waits a bound out waits this one, and a
// test whose route must end a wait by an event rather than run it out sets
// that wait past any host's cost (`metadata::TestWaitBounds`).
#[cfg(test)]
const RESET_DRAIN_DEADLINE: Duration = Duration::from_millis(2000);

impl TenantWorkspace {
    /// Reset the workspace's storage, `POST /api/storage/reset`, in the mode
    /// the body its admit binds names ([`perform_reset`]). A workspace that
    /// is held, missing or being reopened is answered as every route answers
    /// it, before anything is let go. The reset then runs to its end even if
    /// the client drops its request.
    ///
    /// An admit that is not this tenant's own for this operation is refused
    /// before the workspace is looked for, with nothing reset.
    pub(crate) async fn op_storage_reset(
        &self,
        state: &Arc<AppState>,
        admit: Admit<StorageReset>,
    ) -> Response {
        let (body, expected) = match admit.verify_on(self, state) {
            Ok(Admitted {
                input, expected, ..
            }) => (input, expected),
            Err(refused) => return refused.into_response(),
        };
        // The swap below outlives this call's borrow of the state.
        let state = Arc::clone(state);
        // settings_disabled is enforced by `tunnel_guard::settings_guard`
        // at the router layer; no per-handler gate.
        let mode: ResetMode = body.mode.into();
        if let Err(e) = self.snapshot().map(|(workspace, _)| workspace) {
            return err_state(&e);
        }
        // The reset runs on the runtime, its filesystem work (the wipe, the
        // reopen, the editors' writes) on the blocking pool: every wait it makes,
        // for the cell, a path's lock, the editors and the workspace's release,
        // takes no thread of the pool. It runs as a task of its own, so a request
        // dropped while the workspace is out of its cell leaves the swap to put
        // one back.
        let swap = crate::routes::run_to_end("reset", async move {
            perform_reset(&state, mode, expected).await
        });
        match swap.await {
            Ok(Ok(report)) => Json(ResetResponse {
                removed_entries: report.removed_entries,
            })
            .into_response(),
            Ok(Err(e)) => err_from_reset(&e),
            Err(failed) => failed.into_response(),
        }
    }
}

/// The handler of `POST /api/storage/reset` as a test calls it, a plain
/// function: the route's own handler over a row minted for the test.
#[cfg(test)]
pub(crate) async fn api_storage_reset(
    State(state): State<Arc<AppState>>,
    body: Json<ResetBody>,
) -> Response {
    crate::routes::api_storage_reset(Row::test_minted(&state), State(state), body).await
}

#[derive(Debug)]
enum ResetError {
    Busy,
    /// An Everything reset would wipe the recovery records of these paths,
    /// whose text did not reach their files, or which it cannot read or use;
    /// beside them, the drafts the refusal's reopen keeps the text of a gone
    /// file in.
    Unwritten(Unsettled, Vec<KeptDraft>),
    /// The guard at the wipe refused over records that reached the store
    /// after the scan, or that the scan could not see; beside it, the drafts
    /// the refusal's reopen keeps the text of a gone file in.
    Held(Box<chan_workspace::ChanError>, Vec<KeptDraft>),
    /// The fill of the cell met the gate in another generation than the
    /// reset's first root fence began, after the reset had closed the gate
    /// and let its workspace go ([`LateStale`]): the cell is empty and the
    /// tenant asks for its workspace again.
    LateStale,
    Core(chan_workspace::ChanError),
    Poisoned(&'static str),
}

impl From<WorkspaceCellInstallError> for ResetError {
    fn from(error: WorkspaceCellInstallError) -> Self {
        match error {
            WorkspaceCellInstallError::Poisoned(what) => Self::Poisoned(what),
        }
    }
}

fn err_from_reset(e: &ResetError) -> Response {
    match e {
        ResetError::Busy => {
            let mut response = err(
                StatusCode::CONFLICT,
                "workspace busy: in-flight requests still hold the workspace; \
                 retry in a moment"
                    .into(),
            );
            response
                .headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static("1"));
            response
        }
        ResetError::Unwritten(unwritten, drafts) => unsaved_text_refusal(
            unwritten,
            drafts,
            UNSETTLED_WHY,
            "an Everything reset would wipe it, so nothing was reset",
        ),
        ResetError::Held(error, drafts) => {
            crate::routes::metadata::held_records_refusal(error, drafts, None)
        }
        ResetError::LateStale => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "reset interrupted: the workspace is being reopened".into(),
        ),
        ResetError::Core(c) => err_from(c),
        ResetError::Poisoned(what) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{what} poisoned"),
        ),
    }
}

/// Replace the tenant's workspace cell end-to-end. Holds the write lock the
/// entire time so handlers receive a nonblocking busy result throughout
/// the old-workspace to new-workspace transition, and do not observe the
/// `None` middle state of a swap that ends with a workspace in the cell.
///
/// One ending leaves the cell empty for a while: a reopen that fails past its
/// one retry, or that is still refused over the writer lock when its bound
/// runs out, returns its error with nothing to put back, and the tenant asks
/// for its workspace again on a timer until a reopen fills the cell
/// ([`owe_a_reopen`]). Handlers meanwhile answer that the workspace is being
/// reopened, 503 with `Retry-After`. A workspace no longer registered (an
/// Everything reset drops its row) is not asked for again, and handlers read
/// it as missing.
///
/// Drain protocol: we keep one strong `Arc<Workspace>` aside (`workspace_strong`)
/// after taking the cell out, then poll `Arc::strong_count` until only
/// our copy remains. Holding the write lock means no NEW handler can
/// reborrow the workspace from the cell, so a `strong_count > 1` deadline
/// expiry is a genuine "an MCP tool body / detached task is still pinning
/// the workspace".
///
/// The count does not see a weak reference, which an indexer task or a
/// chan-workspace check can upgrade after the count reads one. So once our
/// copy is dropped we wait for the workspace to be let go by whichever owner
/// lets it go last ([`held_past_release`]): within a bound of its own for
/// that owner, and within another, from the moment no owner is left, for the
/// drop that owner started to release the writer lock. Only then do we ask
/// chan-workspace for the reset.
///
/// On Busy we restore the workspace we started with as the cell (with
/// fresh watcher + indexer). This avoids reopening through chan-workspace,
/// which would race the lingering Arc on the per-workspace flock and fail
/// with `WorkspaceLocked`. A Busy after our copy is dropped has already
/// closed the workspace's sessions; a Busy before it has not, unless the
/// tenant has been told to stop by then: its task owner may abort the
/// flushers before they can read the cell again, so the route flushes and
/// closes the document and drawing sessions before it lets the cell go
/// ([`install_workspace_cell`]).
///
/// A workspace that no owner holds cannot be put back. When its lock is
/// still held at the end of that wait, chan-workspace refuses the reset, the
/// reopen waits for the lock within a bound of its own
/// ([`reopen_released`]), and the answer is Busy over the reopened
/// workspace. A lock that the wait saw free and that chan-workspace then
/// refuses the reset over is another process's, and the answer is that
/// refusal. The reopen waits its bound for that lock too, since only a
/// reopen that succeeds fills the cell: the refusal is answered over the
/// workspace reopened once the other process has let go, and a reset that
/// was done before that process took the lock answers success over it.
///
/// The request was minted in the generation `expected`. The swap's first
/// root fence compares it with the gate's: a reset that waited for the
/// cell's write guard while another swap ran finds the gate past it and
/// answers busy with nothing changed, never taking the cell that swap
/// filled. The swap's own work is admitted in the generation its first
/// fence begins.
async fn perform_reset(
    state: &Arc<AppState>,
    mode: ResetMode,
    expected: u64,
) -> Result<chan_workspace::ResetReport, ResetError> {
    perform_reset_with(state, mode, Arc::new(LiveResetWorkspaceOps), expected).await
}

/// The two calls a reset makes to chan-workspace once it has let its
/// workspace go, so a test can stand in for either. Each runs on the
/// blocking pool.
trait ResetWorkspaceOps: Send + Sync + 'static {
    fn reset_workspace(
        &self,
        tenant: &TenantWorkspace,
        mode: ResetMode,
    ) -> chan_workspace::Result<ResetReport>;

    fn open_workspace(&self, tenant: &TenantWorkspace) -> chan_workspace::Result<Arc<Workspace>>;
}

struct LiveResetWorkspaceOps;

impl ResetWorkspaceOps for LiveResetWorkspaceOps {
    fn reset_workspace(
        &self,
        tenant: &TenantWorkspace,
        mode: ResetMode,
    ) -> chan_workspace::Result<ResetReport> {
        tenant.library.reset_workspace(&tenant.root, mode)
    }

    fn open_workspace(&self, tenant: &TenantWorkspace) -> chan_workspace::Result<Arc<Workspace>> {
        tenant.library.open_workspace(&tenant.root)
    }
}

async fn perform_reset_with(
    state: &Arc<AppState>,
    mode: ResetMode,
    ops: Arc<impl ResetWorkspaceOps>,
    expected: u64,
) -> Result<ResetReport, ResetError> {
    #[cfg(test)]
    super::metadata::test_swap_hold(state).await;
    // Snapshot configuration before entering the destructive window. A
    // poisoned config lock is a server fault, but it must not also remove the
    // workspace cell.
    let search_aggression = workspace_search_aggression(state)?;
    let mut cell_guard = Arc::clone(&state.workspace.cell).write_owned().await;
    // The first root fence: with the tree exclusive, no admission of this
    // generation holds anything, and the workspace leaves the cell as the
    // gate closes to ordinary work and begins a new generation. The tree is
    // let go before any wait below. A fence not had in time, or one that
    // finds the gate past the request's generation, answers busy before
    // anything changed.
    let Ok(fence) = crate::path_gate::entry(state.workspace.gate.fence(Some(expected), None)).await
    else {
        return Err(ResetError::Busy);
    };
    let Some(cell) = cell_guard.take() else {
        return Err(ResetError::Busy);
    };
    // The swap's own work, its closes, its records, its restores and its
    // fill, is admitted in the generation this fence begins.
    let owner = fence.close();
    drop(fence);
    // Stop the watcher and the indexer first so neither keeps a Workspace
    // ref alive past our drop. The kept strong Arc is what the drain counts
    // against: whatever strong refs remain belong to in-flight handlers, MCP
    // tool bodies, or the detached tokio tasks the dropped Indexer struct
    // left behind.
    let workspace_strong = let_the_cell_go(cell).await;
    let lock_dir = workspace_strong.paths().lock.clone();
    let drain_bound = RESET_DRAIN_DEADLINE;
    #[cfg(all(test, unix))]
    let drain_bound = super::metadata::test_wait_bound(
        &workspace_strong.paths().lock,
        super::metadata::RouteWait::Drain,
        drain_bound,
    );
    if !drained(&workspace_strong, drain_bound).await {
        // Outstanding clones never dropped. Restore the original
        // workspace Arc as the cell with a fresh watcher + indexer; the
        // caller retries the reset. Reusing `workspace_strong` instead
        // of reopening sidesteps chan-workspace's per-workspace flock (which
        // a lingering Arc still holds).
        let filled = install_workspace_cell(
            state,
            &mut cell_guard,
            workspace_strong,
            search_aggression,
            owner,
        )
        .await;
        return Err(match filled {
            Ok(()) => ResetError::Busy,
            Err(LateStale) => interrupted(state, lock_dir, &ops, search_aggression),
        });
    }
    // From here to the end no push changes a document or a drawing: what the
    // closing flush below finds written stays written through the close.
    let _frozen = EditorFreeze::new(state);
    // Admission succeeded. Flush dirty authorities against the old workspace
    // and close sessions before releasing its writer lock. An Everything
    // reset wipes the recovery records and the drafts, so it first loads the
    // records the opens left, making no draft of one whose file is gone,
    // then flushes with every session open; text that is still not on disk
    // (a failed write, an unresolved conflict, a record no session holds or
    // that cannot be read or used, a record whose file is gone) refuses the
    // reset with nothing closed: the sessions keep their text and their
    // records, the terminals stay open, and the cell is restored, whose
    // reopen keeps a gone file's text as a draft and tells of it.
    let wipes_records = matches!(mode, ResetMode::Everything);
    let keep = if wipes_records {
        Keep::UnwrittenAndRecords
    } else {
        Keep::Nothing
    };
    // A session whose path was not admitted in time is not closed: it
    // keeps its text and its record, the cell is restored and the gate
    // opened again, and the reset answers busy.
    let Ok(unwritten) =
        close_workspace_sessions(state, &workspace_strong, "reset", keep, owner).await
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
            Ok(()) => ResetError::Busy,
            Err(LateStale) => interrupted(state, lock_dir, &ops, search_aggression),
        });
    };
    if wipes_records && !unwritten.is_empty() {
        let filled = install_workspace_cell(
            state,
            &mut cell_guard,
            workspace_strong,
            search_aggression,
            owner,
        )
        .await;
        if filled.is_err() {
            return Err(interrupted(state, lock_dir, &ops, search_aggression));
        }
        // The reopen kept the text of a refused path whose file is gone as a
        // draft: the refusal says where it is now.
        let drafts = kept_drafts(state, cell_guard.as_ref(), &unwritten.paths).await;
        return Err(ResetError::Unwritten(unwritten, drafts));
    }
    // Drop our reference, then wait for the workspace's last owner to let it
    // go, so chan-workspace's flock is released before `reset_workspace`
    // verifies exclusive access.
    let released = Arc::downgrade(&workspace_strong);
    let_go_of(workspace_strong).await;
    let releasing = match held_past_release(&released, &lock_dir, RESET_DRAIN_DEADLINE).await {
        Release::Held(workspace) => {
            let filled =
                install_workspace_cell(state, &mut cell_guard, workspace, search_aggression, owner)
                    .await;
            return Err(match filled {
                Ok(()) => ResetError::Busy,
                Err(LateStale) => interrupted(state, lock_dir, &ops, search_aggression),
            });
        }
        Release::LetGo => false,
        Release::LockNotFreed => true,
    };
    // Compute the wipe and restoration independently. Even a partial wipe
    // must run through open_workspace so its lazily-created skeleton is
    // repaired before the operation error is returned. A failed reopen is
    // itself one of the states this route has to recover from.
    let reset_result = {
        let (state, ops) = (Arc::clone(state), Arc::clone(&ops));
        on_the_pool("reset the workspace", move || {
            ops.reset_workspace(&state.workspace, mode)
        })
        .await
    };
    if wipes_records && reset_result.is_ok() {
        // The records and drafts the notices name are gone, whatever the
        // reopen finds: an Everything reset drops the workspace's row, so its
        // reopen fails.
        state.workspace.docs.clear_recovery_notices();
        state.workspace.scenes.clear_recovery_notices();
    }
    let reopened = match reopen_released(RESET_DRAIN_DEADLINE, &lock_dir, || {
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
                RESET_DRAIN_DEADLINE,
                lock_dir,
                open,
                search_aggression,
            );
            return Err(ResetError::Core(error));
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
        return Err(interrupted(state, lock_dir, &ops, search_aggression));
    }

    match (reset_result, reopened.recovered_from) {
        // The lock this route gave up waiting for was still on its way out
        // when chan-workspace refused the reset over it, and is free again by
        // the reopen: nothing was reset, and a retry finds it free. A lock
        // refusal after the wait saw the lock free is another process's, and
        // answers as that. A lock the reopen waited for is in neither
        // answer: a reset that was done answers success over the workspace
        // it reopened.
        (Err(error), _) if releasing && lock_still_held(&error) => Err(ResetError::Busy),
        (Err(error), _) => Err(refused_at_wipe(state, cell_guard.as_ref(), error).await),
        (Ok(_), Some(error)) => Err(ResetError::Core(error)),
        (Ok(report), None) => Ok(report),
    }
}

/// A late `Stale` at a reset's fill ([`LateStale`]): the cell is left empty
/// and the gate closed, the tenant owes its cell a workspace, asked for with
/// the reset's own reopen ([`owe_the_workspace`]), and the reset answers
/// that it was interrupted.
fn interrupted(
    state: &Arc<AppState>,
    lock_dir: std::path::PathBuf,
    ops: &Arc<impl ResetWorkspaceOps>,
    search_aggression: SearchAggression,
) -> ResetError {
    let ops = Arc::clone(ops);
    let open: Reopen = Arc::new(move |tenant: &TenantWorkspace| ops.open_workspace(tenant));
    owe_the_workspace(
        state,
        RESET_DRAIN_DEADLINE,
        lock_dir,
        open,
        search_aggression,
    );
    ResetError::LateStale
}

/// The error of a reset chan-workspace refused. A refusal of the guard at
/// the wipe names, as the scan's refusal does, the drafts the reopen that
/// followed it keeps the text of a refused record whose file is gone in.
async fn refused_at_wipe(
    state: &Arc<AppState>,
    cell: Option<&WorkspaceCell>,
    error: chan_workspace::ChanError,
) -> ResetError {
    let paths = match &error {
        chan_workspace::ChanError::UnsavedRecoveryText {
            records,
            unreadable,
            ..
        } => crate::path_gate::doc_sessions::recovery::held_paths(records, unreadable),
        _ => return ResetError::Core(error),
    };
    let drafts = kept_drafts(state, cell, &paths).await;
    ResetError::Held(Box::new(error), drafts)
}

/// The drafts the registries' notices say hold the text of `paths`, whose
/// files are gone, documents and drawings: those still at their names in the
/// workspace `cell` holds, looked at on the pool, or every one the notices
/// name where no cell is there to look in or the look failed.
async fn kept_drafts(
    state: &Arc<AppState>,
    cell: Option<&WorkspaceCell>,
    paths: &[String],
) -> Vec<KeptDraft> {
    let looked = match cell {
        Some(cell) => {
            let (state, workspace) = (Arc::clone(state), Arc::clone(&cell.workspace));
            crate::routes::run_blocking("look at recovered drafts", move || {
                let mut notices = state.workspace.docs.recovery_notices_on_disk(&workspace);
                notices.extend(state.workspace.scenes.recovery_notices_on_disk(&workspace));
                notices
            })
            .await
            .ok()
        }
        None => None,
    };
    let notices = looked.unwrap_or_else(|| {
        let mut notices = state.workspace.docs.recovery_notices();
        notices.extend(state.workspace.scenes.recovery_notices());
        notices
    });
    notices
        .into_iter()
        .filter_map(|notice| match notice {
            RecoveryNotice::Draft { path, draft, .. } if paths.contains(&path) => {
                Some(KeptDraft { path, draft })
            }
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[cfg(unix)]
    use std::time::Instant;

    use tempfile::TempDir;

    #[cfg(unix)]
    use super::super::metadata::another_processes_lock;
    use super::super::metadata::inject_test_watch_registration_failure;
    #[cfg(unix)]
    use super::super::metadata::install_test_session_close_gate;
    use super::super::metadata::on_test_cell_fill;
    #[cfg(unix)]
    use super::super::metadata::LetsGo;
    use crate::state::test_support::workspace_app_state;

    struct ResetTestState {
        _config: TempDir,
        _root: TempDir,
        state: Arc<AppState>,
    }

    struct FaultingResetWorkspaceOps {
        fail_reset: bool,
        open_failures_remaining: AtomicUsize,
        open_calls: AtomicUsize,
        /// Every open answers that the workspace is not registered.
        unregistered: bool,
    }

    impl FaultingResetWorkspaceOps {
        fn failing_reset() -> Arc<Self> {
            Arc::new(Self {
                fail_reset: true,
                open_failures_remaining: AtomicUsize::new(0),
                open_calls: AtomicUsize::new(0),
                unregistered: false,
            })
        }

        fn failing_open_once() -> Arc<Self> {
            Self::failing_open(1)
        }

        /// The first `failures` opens fail, the rest open the workspace.
        fn failing_open(failures: usize) -> Arc<Self> {
            Arc::new(Self {
                fail_reset: false,
                open_failures_remaining: AtomicUsize::new(failures),
                open_calls: AtomicUsize::new(0),
                unregistered: false,
            })
        }

        fn unregistered() -> Arc<Self> {
            Arc::new(Self {
                fail_reset: false,
                open_failures_remaining: AtomicUsize::new(0),
                open_calls: AtomicUsize::new(0),
                unregistered: true,
            })
        }
    }

    impl ResetWorkspaceOps for FaultingResetWorkspaceOps {
        fn reset_workspace(
            &self,
            tenant: &TenantWorkspace,
            mode: ResetMode,
        ) -> chan_workspace::Result<ResetReport> {
            if self.fail_reset {
                return Err(chan_workspace::ChanError::Io(
                    "injected reset failure".into(),
                ));
            }
            tenant.library.reset_workspace(&tenant.root, mode)
        }

        fn open_workspace(
            &self,
            tenant: &TenantWorkspace,
        ) -> chan_workspace::Result<Arc<Workspace>> {
            self.open_calls.fetch_add(1, Ordering::SeqCst);
            if self.unregistered {
                return Err(chan_workspace::ChanError::WorkspaceNotRegistered(
                    tenant.root.clone(),
                ));
            }
            let failures = self.open_failures_remaining.load(Ordering::SeqCst);
            if failures > 0 {
                self.open_failures_remaining
                    .store(failures - 1, Ordering::SeqCst);
                return Err(chan_workspace::ChanError::Io(
                    "injected open failure".into(),
                ));
            }
            tenant.library.open_workspace(&tenant.root)
        }
    }

    fn reset_test_state() -> ResetTestState {
        reset_test_state_stopped_by(None)
    }

    /// [`reset_test_state`] over the tenant stop signal `stopped`, when the
    /// test sends that signal itself.
    fn reset_test_state_stopped_by(
        stopped: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> ResetTestState {
        let config = TempDir::new().expect("config tempdir");
        let root = TempDir::new().expect("workspace tempdir");
        let library =
            chan_workspace::Library::open_at(config.path().join("config.toml")).expect("library");
        library
            .register_workspace(root.path())
            .expect("register workspace");
        let workspace = library.open_workspace(root.path()).expect("workspace");
        let base = workspace_app_state(library, root.path().to_path_buf(), workspace);
        let shutdown_rx = stopped.unwrap_or_else(|| base.shutdown_rx.clone());
        let state = Arc::new(AppState {
            instance_id: "reset-test".to_string(),
            shutdown_rx,
            ..base
        });

        ResetTestState {
            _config: config,
            _root: root,
            state,
        }
    }

    #[test]
    fn err_from_reset_maps_poisoned_locks_to_500() {
        let response = err_from_reset(&ResetError::Poisoned("workspace cell lock"));
        let status = response.into_response().into_parts().0.status;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn busy_reset_preserves_live_sessions_and_success_flushes_then_closes() {
        check_busy_sessions_then_success(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn busy_import_preserves_live_sessions_and_success_flushes_then_closes() {
        check_busy_sessions_then_success(true).await;
    }

    /// A reset whose first root fence meets a fence raised in the tenant's
    /// gate, work that holds its fences alone, answers busy before anything
    /// changed: the cell holds the workspace it held, the gate is open in the
    /// generation it was in, and no session was closed. Once the fence is
    /// lowered the reset completes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_beside_a_raised_fence_answers_busy_before_anything_changed() {
        check_a_raised_fence_refuses_the_first_root_fence(false).await;
    }

    /// An import beside a raised fence answers busy before anything changed,
    /// as a reset does, and completes once the fence is lowered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_beside_a_raised_fence_answers_busy_before_anything_changed() {
        check_a_raised_fence_refuses_the_first_root_fence(true).await;
    }

    fn import_body(archive: &[u8]) -> axum::body::Body {
        let mut body = b"--import\r\nContent-Disposition: form-data; name=\"rescan\"\r\n\r\nfalse\r\n--import\r\nContent-Disposition: form-data; name=\"file\"; filename=\"metadata.tar.zst\"\r\n\r\n".to_vec();
        body.extend_from_slice(archive);
        body.extend_from_slice(b"\r\n--import--\r\n");
        axum::body::Body::from(body)
    }

    async fn session_operation(state: Arc<AppState>, archive: Option<&[u8]>) -> Response {
        use axum::http::Request;
        use tower::ServiceExt;
        if let Some(archive) = archive {
            crate::path_gate::top_level(
                axum::Router::new()
                    .route(
                        "/import",
                        axum::routing::post(super::super::metadata::api_metadata_import),
                    )
                    .with_state(state)
                    .oneshot(
                        Request::post("/import")
                            .header("content-type", "multipart/form-data; boundary=import")
                            .body(import_body(archive))
                            .unwrap(),
                    ),
            )
            .await
            .unwrap()
        } else {
            crate::path_gate::top_level(api_storage_reset(
                State(state),
                Json(ResetBody {
                    mode: ResetModeView::Workspace,
                }),
            ))
            .await
        }
    }

    /// A runtime whose blocking pool has `threads` threads.
    fn runtime_with_pool(threads: usize) -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(threads)
            .enable_all()
            .build()
            .expect("runtime")
    }

    /// A reset and an import with a live document and drawing holding
    /// unwritten text end on a blocking pool of one thread: no thread of the
    /// pool waits for the record and file writes their close asks of the
    /// pool.
    #[test]
    fn a_reset_and_an_import_with_live_editors_end_on_a_pool_of_one() {
        for import in [false, true] {
            let runtime = runtime_with_pool(1);
            let test = runtime.block_on(async { reset_test_state() });
            let state = test.state.clone();
            let answered = runtime.block_on(async {
                let workspace = state.workspace.test_workspace().unwrap();
                workspace.write_text("live.md", "original").unwrap();
                workspace
                    .write_text(
                        "board.excalidraw",
                        r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
                    )
                    .unwrap();
                let archive = import.then(|| {
                    let dir = tempfile::tempdir().unwrap();
                    let path = dir.path().join("metadata.tar.zst");
                    state
                        .workspace.library
                        .export_metadata_archive(
                            &state.workspace.root,
                            &path,
                            chan_workspace::MetadataExportOptions {
                                chan_version: "test".into(),
                            },
                        )
                        .unwrap();
                    std::fs::read(path).unwrap()
                });
                let mut doc = state
                    .workspace.docs
                    .attach(&workspace, "live.md", "w1", None)
                    .await
                    .unwrap();
                let _doc_frames = doc.take_frames();
                doc.session().apply_replace("writer", "dirty content").unwrap();
                let mut canvas = state
                    .workspace.scenes
                    .attach(&workspace, "board.excalidraw", "w1")
                    .await
                    .unwrap();
                let _canvas_frames = canvas.take_frames();
                canvas
                    .push(
                        vec![serde_json::json!({
                            "id": "x", "type": "rectangle", "version": 1, "versionNonce": 1,
                            "index": "a1", "isDeleted": false,
                        })],
                        None,
                        None,
                    )
                    .unwrap();
                drop(workspace);
                let answer = tokio::time::timeout(
                    Duration::from_secs(20),
                    session_operation(state.clone(), archive.as_deref()),
                )
                .await
                .map(|response| response.status());
                drop((doc, canvas));
                answer
            });
            runtime.shutdown_background();
            let answered = answered.unwrap_or_else(|_| {
                panic!(
                    "the {} with live editors did not end on a blocking pool of one",
                    if import { "import" } else { "reset" }
                )
            });
            assert!(
                matches!(answered, StatusCode::OK | StatusCode::CONFLICT),
                "the {} answered {answered}",
                if import { "import" } else { "reset" }
            );
        }
    }

    /// A reset or an import whose request is dropped while it swaps the
    /// workspace (the page's own deadline, a closed tab, a tunnel substream
    /// that ended) runs to its end: the cell is filled again, the text a
    /// live session held reached its file, and the next save is answered.
    /// A swap cut short at the drop would leave the tenant with no
    /// workspace, every request answered with a permanent 500, until the
    /// process restarts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_or_an_import_whose_request_is_dropped_mid_swap_runs_to_its_end() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        for import in [false, true] {
            let test = reset_test_state();
            let state = test.state.clone();
            let workspace = state.workspace.test_workspace().unwrap();
            workspace.write_text("live.md", "original").unwrap();
            let archive = import.then(|| {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("metadata.tar.zst");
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
                std::fs::read(path).unwrap()
            });
            let mut doc = state
                .workspace
                .docs
                .attach(&workspace, "live.md", "w1", None)
                .await
                .unwrap();
            let frames = doc.take_frames();
            doc.session()
                .apply_replace("writer", "dirty content")
                .unwrap();
            let epoch = doc.session().epoch();
            // An outside reference keeps the swap at its first wait, with the
            // workspace out of its cell, when the request is dropped.
            let route = {
                let state = state.clone();
                tokio::spawn(async move { session_operation(state, archive.as_deref()).await })
            };
            tokio::time::sleep(Duration::from_millis(300)).await;
            route.abort();
            let _ = route.await;
            drop(workspace);
            drop((doc, frames));
            let filled = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    match state.workspace.test_workspace() {
                        Ok(workspace) => break workspace,
                        Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
                    }
                }
            })
            .await;
            let Ok(filled) = filled else {
                panic!(
                    "the {} whose request was dropped left the tenant with no workspace: {:?}",
                    if import { "import" } else { "reset" },
                    state.workspace.test_workspace().map(drop)
                );
            };
            // Both swaps retain the document history. Save against the
            // checkpoint the closing flush left on disk.
            let (kept, stat) = filled.read_text_with_stat("live.md").unwrap();
            let token = stat.mtime_ns.expect("the flushed file has a time");
            drop(filled);
            let saved = crate::router(state.clone())
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri(format!("/api/fs/live.md?expected_mtime_ns={token}"))
                        .header("content-type", "text/plain; charset=utf-8")
                        .body(Body::from("saved"))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status();
            assert_eq!(
                (kept.as_str(), saved),
                ("dirty content", StatusCode::OK),
                "(the live text in its file, the next save's answer) after the {} whose \
                 request was dropped",
                if import { "import" } else { "reset" }
            );
            let writer = state.workspace.docs.get("live.md").unwrap();
            assert_eq!(writer.epoch(), epoch);
            assert_eq!(writer.attach_count(), 0);
            assert_eq!(
                state
                    .workspace
                    .test_workspace()
                    .unwrap()
                    .read_text("live.md")
                    .unwrap(),
                "saved"
            );
        }
    }

    /// A reset beside an attach of a path whose record is not loaded, the
    /// attach holding the path's lease until its read, answers busy at its
    /// first root fence, before it changes anything, without a thread of the
    /// blocking pool: on a pool of one thread the reset answers busy while
    /// the attach is held, and the attach, let go to read, gets the one
    /// thread and builds its session from the record, which the registry
    /// holds. Documents and drawings.
    #[cfg(unix)]
    #[test]
    fn a_busy_reset_beside_an_attach_of_an_unloaded_record_ends_on_a_pool_of_one() {
        for drawing in [false, true] {
            let runtime = runtime_with_pool(1);
            let test = runtime.block_on(async { reset_test_state() });
            let state = test.state.clone();
            let outcome = runtime.block_on(async {
                let workspace = state.workspace.test_workspace().unwrap();
                let path = if drawing {
                    workspace
                        .write_text(
                            "b.excalidraw",
                            r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
                        )
                        .unwrap();
                    let before = Arc::new(crate::path_gate::scene_sessions::SceneRegistry::new());
                    let mut canvas = before.attach(&workspace, "b.excalidraw", "w0").await.unwrap();
                    let _frames = canvas.take_frames();
                    canvas
                        .push(
                            vec![serde_json::json!({
                                "id": "saved-in-record", "type": "rectangle", "version": 1,
                                "versionNonce": 1, "index": "a1", "isDeleted": false,
                            })],
                            None,
                            None,
                        )
                        .unwrap();
                    before
                        .flush_pass(&workspace, &crate::self_writes::SelfWrites::new())
                        .await;
                    "b.excalidraw"
                } else {
                    workspace.write_text("a.md", "base").unwrap();
                    crate::path_gate::doc_sessions::leave_dirty_record_in(
                        &workspace,
                        "a.md",
                        serde_json::json!([4, [0, " saved-in-record"]]),
                    )
                    .await;
                    "a.md"
                };
                assert!(
                    state.workspace.docs.get(path).is_none() && state.workspace.scenes.get(path).is_none(),
                    "fixture: no session holds the record"
                );
                let (entered_tx, entered) = tokio::sync::oneshot::channel();
                let (release_read, release_rx) = tokio::sync::oneshot::channel();
                let gate = crate::path_gate::doc_sessions::RecordGate {
                    entered: entered_tx,
                    release: release_rx,
                };
                if drawing {
                    state.workspace.scenes.test_hold_next_read(gate);
                } else {
                    state.workspace.docs.test_hold_next_read(gate);
                }
                // The attach answers its session's text and the session it
                // built, by address.
                let attach_task = {
                    let state = state.clone();
                    tokio::spawn(crate::path_gate::top_level(async move {
                        if drawing {
                            state
                                .workspace.scenes
                                .attach(&workspace, path, "w1")
                                .await
                                .map(|handle| {
                                    (
                                        handle.session().http_read_view().content,
                                        Arc::as_ptr(handle.session()) as usize,
                                    )
                                })
                                .map_err(|error| error.to_string())
                        } else {
                            state
                                .workspace.docs
                                .attach(&workspace, path, "w1", None)
                                .await
                                .map(|handle| {
                                    (
                                        handle.session().http_read_view().content,
                                        Arc::as_ptr(handle.session()) as usize,
                                    )
                                })
                                .map_err(|error| error.to_string())
                        }
                    }))
                };
                tokio::time::timeout(Duration::from_secs(10), entered)
                    .await
                    .expect("fixture: the attach holds the path before its read")
                    .unwrap();
                // The reset's first root fence waits for the attach's lease
                // and answers busy at its deadline, the attach still held.
                let reset = tokio::time::timeout(
                    Duration::from_secs(20),
                    reset(&state, ResetModeView::Workspace),
                )
                .await;
                let _ = release_read.send(());
                let outcome = tokio::time::timeout(Duration::from_secs(20), async {
                    (reset.map(|(status, _)| status), attach_task.await.unwrap())
                })
                .await;
                // The session the registry holds for the path once both ended.
                let holds = if drawing {
                    state
                        .workspace.scenes
                        .get(path)
                        .map(|session| Arc::as_ptr(&session) as usize)
                } else {
                    state
                        .workspace.docs
                        .get(path)
                        .map(|session| Arc::as_ptr(&session) as usize)
                };
                outcome.map(|(reset, attached)| (reset, attached, holds))
            });
            let outcome = outcome
                .and_then(|(reset, attached, holds)| reset.map(|reset| (reset, attached, holds)));
            runtime.shutdown_background();
            let (reset_status, attached, holds) = outcome.unwrap_or_else(|_| {
                panic!(
                    "a busy reset beside an attach of an unloaded {} record did not end on a \
                     blocking pool of one",
                    if drawing { "drawing" } else { "document" }
                )
            });
            assert_eq!(
                reset_status,
                StatusCode::CONFLICT,
                "fixture: the reset was busy"
            );
            assert!(
                attached
                    .as_ref()
                    .is_ok_and(|(text, _)| text.contains("saved-in-record")),
                "the attach answered {attached:?}"
            );
            assert_eq!(
                holds,
                attached.as_ref().ok().map(|(_, session)| *session),
                "the registry holds the session the attach built, not one the reload built \
                 over it"
            );
        }
    }

    async fn check_busy_sessions_then_success(import: bool) {
        use crate::terminal_sessions::{CreateOptions, SessionEvent};
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("live.md", "original").unwrap();
        let archive_dir = tempfile::tempdir().unwrap();
        let archive = if import {
            let path = archive_dir.path().join("metadata.tar.zst");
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
            Some(std::fs::read(path).unwrap())
        } else {
            None
        };
        let mut doc = state
            .workspace
            .docs
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let mut frames = doc.take_frames();
        doc.session()
            .apply_replace("writer", "dirty content")
            .unwrap();
        let mut terminal = state
            .terminal_sessions
            .create(CreateOptions {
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
            .unwrap();
        assert!(!state.terminal_sessions.live_child_pids().is_empty());
        let busy = tokio::time::timeout(
            Duration::from_secs(15),
            session_operation(state.clone(), archive.as_deref()),
        )
        .await
        .unwrap();
        let doc_open = state.workspace.docs.get("live.md").is_some();
        let terminal_open = state
            .terminal_sessions
            .roster()
            .iter()
            .any(|entry| entry.id == terminal.id());
        let mut doc_closed = false;
        while let Ok(frame) = frames.try_recv() {
            let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
            doc_closed |= frame["type"] == "closed";
        }
        let mut terminal_closed = false;
        while let Ok(event) = terminal.rx.try_recv() {
            terminal_closed |= matches!(event, SessionEvent::Closed(_) | SessionEvent::Exit(_));
        }
        eprintln!("import={import}, status={}, doc_open={doc_open}, terminal_open={terminal_open}, doc_closed={doc_closed}, terminal_closed={terminal_closed}", busy.status());
        assert_eq!(busy.status(), StatusCode::CONFLICT);
        assert!(doc_open && terminal_open && !doc_closed && !terminal_closed);
        assert!(Arc::ptr_eq(
            &workspace,
            &state.workspace.test_workspace().unwrap()
        ));
        let old_workspace = Arc::downgrade(&workspace);
        drop(workspace);
        let mut success = session_operation(state.clone(), archive.as_deref()).await;
        for _ in 0..10 {
            if success.status() == StatusCode::OK {
                break;
            }
            assert_eq!(success.status(), StatusCode::CONFLICT);
            tokio::time::sleep(Duration::from_millis(50)).await;
            success = session_operation(state.clone(), archive.as_deref()).await;
        }
        assert_eq!(success.status(), StatusCode::OK);
        assert!(state.workspace.docs.get("live.md").is_none());
        assert!(state.terminal_sessions.roster().is_empty());
        assert!(old_workspace.upgrade().is_none());
        assert_eq!(
            state
                .workspace
                .test_workspace()
                .unwrap()
                .read_text("live.md")
                .unwrap(),
            "dirty content"
        );
        assert!(matches!(
            doc.push(
                match state.workspace.test_workspace() {
                    Ok(ref workspace) => Ok(workspace),
                    Err(e) => Err(e),
                },
                1,
                None,
                Vec::new()
            )
            .await,
            Err(crate::path_gate::doc_sessions::PushError::Closed)
        ));
        assert!(std::iter::from_fn(|| frames.try_recv().ok()).any(|frame| {
            let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
            frame["type"] == "closed" && frame["reason"] == if import { "import" } else { "reset" }
        }));
        assert!(
            std::iter::from_fn(|| terminal.rx.try_recv().ok()).any(|event| {
                matches!(
                    event,
                    SessionEvent::Closed(crate::terminal_sessions::CloseReason::Workspace)
                )
            })
        );
    }

    async fn check_a_raised_fence_refuses_the_first_root_fence(import: bool) {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("live.md", "original").unwrap();
        let archive_dir = tempfile::tempdir().unwrap();
        let archive = import.then(|| {
            let path = archive_dir.path().join("metadata.tar.zst");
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
            std::fs::read(path).unwrap()
        });
        let mut doc = state
            .workspace
            .docs
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let mut frames = doc.take_frames();
        let fence = ["notes".to_owned()];
        state
            .workspace
            .gate
            .fences()
            .try_raise(&fence)
            .expect("fixture: a fence raised by hand");
        let generation = state.workspace.gate.test_generation();
        // The test keeps no reference to the workspace: a route its first
        // root fence does not refuse goes on to its drain and its close.
        let started_with = Arc::downgrade(&workspace);
        drop(workspace);

        let busy = tokio::time::timeout(
            Duration::from_secs(15),
            session_operation(state.clone(), archive.as_deref()),
        )
        .await
        .unwrap();
        let status = busy.status();
        let retry_after = busy
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = axum::body::to_bytes(busy.into_body(), usize::MAX)
            .await
            .expect("the answer's body");
        let named_busy = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|body| body.get("error")?.as_str().map(str::to_owned))
            .is_some_and(|error| error.starts_with("workspace busy:"));
        let mut closed = false;
        while let Ok(frame) = frames.try_recv() {
            let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
            closed |= frame["type"] == "closed";
        }
        let same_workspace = state
            .workspace
            .test_workspace()
            .is_ok_and(|current| std::sync::Weak::ptr_eq(&started_with, &Arc::downgrade(&current)));
        assert_eq!(
            (
                status,
                named_busy,
                retry_after.as_deref() == if import { None } else { Some("1") },
                same_workspace,
                state.workspace.gate.test_open(),
                state.workspace.gate.test_generation() == generation,
                state
                    .workspace
                    .docs
                    .get("live.md")
                    .is_some_and(|live| Arc::ptr_eq(&live, doc.session())),
                closed,
            ),
            (
                StatusCode::CONFLICT,
                true,
                true,
                true,
                true,
                true,
                true,
                false
            ),
            "import {import}: (the status, busy named, Retry-After for a reset and none for an \
             import, the same workspace in the cell, the gate open, the same generation, the \
             session open, a session closed)"
        );

        state.workspace.gate.fences().lower(&fence);
        let mut success = session_operation(state.clone(), archive.as_deref()).await;
        for _ in 0..10 {
            if success.status() == StatusCode::OK {
                break;
            }
            assert_eq!(success.status(), StatusCode::CONFLICT, "import {import}");
            tokio::time::sleep(Duration::from_millis(50)).await;
            success = session_operation(state.clone(), archive.as_deref()).await;
        }
        assert_eq!(success.status(), StatusCode::OK, "import {import}");
        assert!(
            state.workspace.docs.get("live.md").is_none(),
            "import {import}: the session is closed"
        );
        assert!(
            std::iter::from_fn(|| frames.try_recv().ok()).any(|frame| {
                let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
                frame["type"] == "closed"
                    && frame["reason"] == if import { "import" } else { "reset" }
            }),
            "import {import}: its page is told of the close"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_whose_first_wait_ends_busy_at_a_stop_flushes_a_document() {
        check_a_busy_first_wait_at_a_stop_flushes(false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_whose_first_wait_ends_busy_at_a_stop_flushes_a_drawing() {
        check_a_busy_first_wait_at_a_stop_flushes(false, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_whose_first_wait_ends_busy_at_a_stop_flushes_a_document() {
        check_a_busy_first_wait_at_a_stop_flushes(true, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_whose_first_wait_ends_busy_at_a_stop_flushes_a_drawing() {
        check_a_busy_first_wait_at_a_stop_flushes(true, true).await;
    }

    // The route reads the stop signal after it has filled the cell: a stop
    // that lands inside the fill is still read, and the route flushes. Read
    // before the fill, that stop would be missed, and with no flusher left
    // to see the cell again the edit would stay unflushed. No clock decides
    // it: the seam sends the stop from inside the fill.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_whose_first_wait_ends_busy_reads_a_stop_sent_inside_its_fill() {
        check_a_busy_first_wait_flushes_at_a_stop(StopSent::InsideTheFill, false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_whose_first_wait_ends_busy_reads_a_stop_sent_inside_its_fill() {
        check_a_busy_first_wait_flushes_at_a_stop(StopSent::InsideTheFill, true, false).await;
    }

    /// When the stop is sent to a route whose first wait ends busy.
    #[derive(Clone, Copy)]
    enum StopSent {
        /// Before the route starts.
        BeforeTheRoute,
        /// From inside the route's fill of the cell, which comes before
        /// its read of the signal.
        InsideTheFill,
    }

    async fn check_a_busy_first_wait_at_a_stop_flushes(import: bool, drawing: bool) {
        check_a_busy_first_wait_flushes_at_a_stop(StopSent::BeforeTheRoute, import, drawing).await;
    }

    /// A tenant told to stop aborts a flusher that has not ended by the end
    /// of its shutdown grace, and a route whose first wait begins as the
    /// stop lands holds the cell for as long as that grace lasts. No flusher
    /// runs here, as after that abort, and no clock decides the outcome:
    /// what is on disk is what the route flushed before it let the cell go.
    async fn check_a_busy_first_wait_flushes_at_a_stop(
        stop_sent: StopSent,
        import: bool,
        drawing: bool,
    ) {
        use crate::terminal_sessions::{CreateOptions, SessionEvent};
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let test = reset_test_state_stopped_by(Some(stopped));
        let state = test.state.clone();
        // This reference is the owner that keeps the route's first wait busy.
        let workspace = state.workspace.test_workspace().unwrap();
        let archive_dir = tempfile::tempdir().unwrap();
        let archive = import.then(|| {
            let path = archive_dir.path().join("metadata.tar.zst");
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
            std::fs::read(path).unwrap()
        });
        let path = if drawing {
            "live.excalidraw"
        } else {
            "live.md"
        };
        // The edit, in a session that nothing has flushed. The attachment
        // stays for the whole operation, as a tab's does.
        let (_attachment, mut frames): (Box<dyn std::any::Any>, _) = if drawing {
            workspace
                .write_text(
                    path,
                    r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
                )
                .unwrap();
            let mut handle = state
                .workspace
                .scenes
                .attach(&workspace, path, "window")
                .await
                .unwrap();
            let frames = handle.take_frames();
            handle
                .push(
                    vec![serde_json::json!({
                        "id": "unflushed", "version": 1, "versionNonce": 10, "index": "a1"
                    })],
                    None,
                    None,
                )
                .unwrap();
            (Box::new(handle), frames)
        } else {
            workspace.write_text(path, "original").unwrap();
            let mut handle = state
                .workspace
                .docs
                .attach(&workspace, path, "window", None)
                .await
                .unwrap();
            let frames = handle.take_frames();
            handle
                .session()
                .apply_replace("writer", "unflushed")
                .unwrap();
            (Box::new(handle), frames)
        };
        let mut terminal = state
            .terminal_sessions
            .create(CreateOptions {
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
            .unwrap();

        match stop_sent {
            StopSent::BeforeTheRoute => stop.send(true).expect("the tenant's state listens"),
            StopSent::InsideTheFill => on_test_cell_fill(&state.workspace.root, move || {
                stop.send(true).expect("the tenant's state listens");
            }),
        }
        let busy = tokio::time::timeout(
            Duration::from_secs(15),
            session_operation(state.clone(), archive.as_deref()),
        )
        .await
        .unwrap();

        assert_eq!(busy.status(), StatusCode::CONFLICT);
        let on_disk = workspace.read_text(path).unwrap();
        assert!(
            on_disk.contains("unflushed"),
            "a route whose first wait ended busy at a stop let the cell go with an \
             edit unflushed: {path} reads {on_disk:?}"
        );
        let session_open = if drawing {
            state.workspace.scenes.get(path).is_some()
        } else {
            state.workspace.docs.get(path).is_some()
        };
        assert!(
            !session_open,
            "the route flushed a session at a stop and left it open"
        );
        // The stop is the process's exit: the close lets the attachment go,
        // its outbox ending after the session's last frame, and tells it no
        // `closed`, so its page dials again once the server is back.
        let mut told_closed = false;
        let let_go = loop {
            match frames.try_recv() {
                Ok(frame) => {
                    let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
                    told_closed |= frame["type"] == "closed";
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break true,
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break false,
            }
        };
        assert!(
            let_go && !told_closed,
            "the session's attachment at a stop: let go {let_go}, told `closed` {told_closed}"
        );
        assert!(
            state
                .terminal_sessions
                .roster()
                .iter()
                .any(|entry| entry.id == terminal.id()),
            "a busy route closed a terminal at a stop"
        );
        assert!(
            !std::iter::from_fn(|| terminal.rx.try_recv().ok())
                .any(|event| matches!(event, SessionEvent::Closed(_) | SessionEvent::Exit(_))),
            "a busy route told a terminal that it closed at a stop"
        );
        assert!(
            Arc::ptr_eq(&workspace, &state.workspace.test_workspace().unwrap()),
            "a busy route did not put back the workspace it started with"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn perform_reset_answers_busy_when_the_cell_is_already_taken() {
        let test = reset_test_state();
        test.state
            .workspace
            .cell
            .try_write()
            .expect("workspace cell lock")
            .take()
            .expect("workspace cell");

        let error = perform_reset(
            &test.state,
            ResetMode::State,
            test.state.workspace.gate.test_generation(),
        )
        .await
        .expect_err("reset must be busy");

        assert!(matches!(error, ResetError::Busy));
        let response = err_from_reset(&error);
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response.headers().get(RETRY_AFTER).unwrap(), "1");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn poisoned_server_config_does_not_remove_the_workspace_cell() {
        let test = reset_test_state();
        let state = test.state.clone();
        let original = state.workspace.test_workspace().expect("workspace");
        let poison_state = state.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poison_state.server_config.lock().expect("server config");
            panic!("poison server config");
        })
        .join();

        let result = perform_reset(
            &state,
            ResetMode::State,
            state.workspace.gate.test_generation(),
        )
        .await;

        assert!(matches!(
            result,
            Err(ResetError::Poisoned("server config lock"))
        ));
        let restored = state
            .workspace
            .test_workspace()
            .expect("workspace remains installed");
        assert!(Arc::ptr_eq(&original, &restored));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn poisoned_server_config_does_not_remove_a_busy_workspace_cell() {
        let test = reset_test_state();
        let state = test.state.clone();
        let external = state
            .workspace
            .test_workspace()
            .expect("external workspace holder");
        let poison_state = state.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poison_state.server_config.lock().expect("server config");
            panic!("poison server config");
        })
        .join();

        let result = perform_reset(
            &state,
            ResetMode::State,
            state.workspace.gate.test_generation(),
        )
        .await;

        assert!(matches!(
            result,
            Err(ResetError::Poisoned("server config lock"))
        ));
        let restored = state
            .workspace
            .test_workspace()
            .expect("workspace remains installed");
        assert!(Arc::ptr_eq(&external, &restored));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reset_failure_reopens_and_reinstalls_the_workspace() {
        let test = reset_test_state();

        let result = perform_reset_with(
            &test.state,
            ResetMode::State,
            FaultingResetWorkspaceOps::failing_reset(),
            test.state.workspace.gate.test_generation(),
        )
        .await;

        assert!(matches!(
            result,
            Err(ResetError::Core(chan_workspace::ChanError::Io(message)))
                if message == "injected reset failure"
        ));
        test.state
            .workspace
            .test_workspace()
            .expect("failed reset must reinstall the workspace");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transient_open_failure_retries_and_reinstalls_the_workspace() {
        let test = reset_test_state();
        let ops = FaultingResetWorkspaceOps::failing_open_once();

        let result = perform_reset_with(
            &test.state,
            ResetMode::State,
            Arc::clone(&ops),
            test.state.workspace.gate.test_generation(),
        )
        .await;

        assert!(matches!(
            result,
            Err(ResetError::Core(chan_workspace::ChanError::Io(message)))
                if message == "injected open failure"
        ));
        assert_eq!(ops.open_failures_remaining.load(Ordering::SeqCst), 0);
        assert_eq!(ops.open_calls.load(Ordering::SeqCst), 2);
        test.state
            .workspace
            .test_workspace()
            .expect("reopen recovery must reinstall the workspace");
    }

    /// A reopen that fails past its retry, with the old workspace let go,
    /// leaves the cell empty for a while, not until the process restarts:
    /// requests answer a retryable 503 meanwhile, and the tenant asks for
    /// its workspace again on a timer until a reopen fills the cell, here at
    /// the second ask after the reset's own two.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reopen_that_fails_past_its_retry_is_asked_again_until_it_fills_the_cell() {
        let test = reset_test_state();
        let ops = FaultingResetWorkspaceOps::failing_open(3);

        let result = perform_reset_with(
            &test.state,
            ResetMode::State,
            Arc::clone(&ops),
            test.state.workspace.gate.test_generation(),
        )
        .await;

        assert!(
            matches!(
                &result,
                Err(ResetError::Core(chan_workspace::ChanError::Io(message)))
                    if message == "injected open failure"
            ),
            "{:?}",
            result.as_ref().err()
        );
        let meanwhile = err_state(
            &test
                .state
                .workspace
                .test_workspace()
                .expect_err("both of the reset's reopens failed"),
        );
        let answered = (
            meanwhile.status(),
            meanwhile.headers().get(RETRY_AFTER).is_some(),
        );
        let filled = tokio::time::timeout(Duration::from_secs(20), async {
            while test.state.workspace.test_workspace().is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok();
        assert_eq!(
            (answered, filled, ops.open_calls.load(Ordering::SeqCst)),
            ((StatusCode::SERVICE_UNAVAILABLE, true), true, 4),
            "((the answer meanwhile, Retry-After), the cell filled, opens asked)"
        );
    }

    /// A reopen refused because the workspace is no longer registered (an
    /// Everything reset dropped its row, or another process forgot it) is
    /// not asked again: no later reopen can fill the cell, and a request
    /// answers the missing workspace as the server fault it is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reopen_of_a_workspace_no_longer_registered_is_not_asked_again() {
        let test = reset_test_state();
        let ops = FaultingResetWorkspaceOps::unregistered();

        let result = perform_reset_with(
            &test.state,
            ResetMode::State,
            Arc::clone(&ops),
            test.state.workspace.gate.test_generation(),
        )
        .await;
        // Past several of a retry's waits.
        tokio::time::sleep(Duration::from_secs(2)).await;

        assert!(
            matches!(
                &result,
                Err(ResetError::Core(
                    chan_workspace::ChanError::WorkspaceNotRegistered(_)
                ))
            ),
            "{:?}",
            result.as_ref().err()
        );
        let response = err_state(
            &test
                .state
                .workspace
                .test_workspace()
                .expect_err("no workspace fills the cell"),
        );
        assert_eq!(
            (
                response.status(),
                response.headers().get(RETRY_AFTER).is_none(),
                ops.open_calls.load(Ordering::SeqCst)
            ),
            (StatusCode::INTERNAL_SERVER_ERROR, true, 2),
            "(the answer, no Retry-After, opens asked)"
        );
    }

    /// A swap that ends after its tenant was told to stop fills the cell
    /// with editors no flusher will close: the tenant's task owner aborts the
    /// flushers at the end of their grace, which a swap can outlast. So the
    /// fill reads the stop once the cell is filled and closes the editors as
    /// a stopped flusher would: the session it loaded from a record is
    /// written to its file and closed. With no stop the fill leaves that
    /// session to the flushers. A reset and an import, each done.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_swap_that_ends_after_its_tenants_stop_closes_the_editors_it_fills() {
        for import in [false, true] {
            for stopped in [false, true] {
                let (stop, stop_rx) = tokio::sync::watch::channel(false);
                let test = reset_test_state_stopped_by(Some(stop_rx));
                let state = test.state.clone();
                let archive_dir = tempfile::tempdir().unwrap();
                let archive = {
                    let workspace = state.workspace.test_workspace().unwrap();
                    workspace.write_text("a.md", "base").unwrap();
                    crate::path_gate::doc_sessions::leave_dirty_record_in(
                        &workspace,
                        "a.md",
                        serde_json::json!([4, [0, " recovered"]]),
                    )
                    .await;
                    import.then(|| {
                        let path = archive_dir.path().join("metadata.tar.zst");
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
                        std::fs::read(path).unwrap()
                    })
                };
                if stopped {
                    stop.send(true).unwrap();
                }
                let status = session_operation(state.clone(), archive.as_deref())
                    .await
                    .status();
                let loaded = state.workspace.docs.get("a.md").is_some();
                let on_disk = state
                    .workspace
                    .test_workspace()
                    .unwrap()
                    .read_text("a.md")
                    .unwrap();
                assert_eq!(
                    (status, loaded, on_disk.as_str()),
                    (
                        StatusCode::OK,
                        !stopped,
                        if stopped { "base recovered" } else { "base" }
                    ),
                    "(the answer, the record's session loaded, the file) after {} {} a stop",
                    if import { "an import" } else { "a reset" },
                    if stopped {
                        "that ended after"
                    } else {
                        "with no"
                    }
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handler_reports_a_missing_cell_as_a_permanent_fault() {
        let test = reset_test_state();
        test.state
            .workspace
            .cell
            .try_write()
            .expect("workspace cell lock")
            .take()
            .expect("workspace cell");

        let response = crate::path_gate::top_level(api_storage_reset(
            State(test.state),
            Json(ResetBody {
                mode: ResetModeView::Workspace,
            }),
        ))
        .await;

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(response.headers().get(RETRY_AFTER).is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watcher_failure_keeps_a_successful_reset_serving() {
        let test = reset_test_state();
        inject_test_watch_registration_failure(&test.state.workspace.root);

        let result = perform_reset(
            &test.state,
            ResetMode::State,
            test.state.workspace.gate.test_generation(),
        )
        .await;

        assert!(result.is_ok());
        test.state
            .workspace
            .test_workspace()
            .expect("watcher failure must keep the workspace serving");
        let cell = test
            .state
            .workspace
            .cell
            .try_read()
            .expect("workspace cell lock");
        assert!(cell
            .as_ref()
            .expect("workspace cell")
            .watch_handle
            .is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watcher_failure_keeps_a_busy_reset_serving() {
        let test = reset_test_state();
        let external = test
            .state
            .workspace
            .test_workspace()
            .expect("external workspace holder");
        inject_test_watch_registration_failure(&test.state.workspace.root);

        let result = perform_reset(
            &test.state,
            ResetMode::State,
            test.state.workspace.gate.test_generation(),
        )
        .await;

        assert!(matches!(result, Err(ResetError::Busy)));
        let restored = test
            .state
            .workspace
            .test_workspace()
            .expect("watcher failure must restore the busy workspace");
        assert!(Arc::ptr_eq(&external, &restored));
        drop(restored);
        let cell = test
            .state
            .workspace
            .cell
            .try_read()
            .expect("workspace cell lock");
        assert!(cell
            .as_ref()
            .expect("workspace cell")
            .watch_handle
            .is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handler_reset_completes_without_an_external_workspace_holder() {
        let test = reset_test_state();

        let response = crate::path_gate::top_level(api_storage_reset(
            State(test.state),
            Json(ResetBody {
                mode: ResetModeView::Workspace,
            }),
        ))
        .await;

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handler_reset_restores_busy_cell_and_succeeds_after_holder_drops() {
        let test = reset_test_state();
        let state = test.state.clone();
        let external = state
            .workspace
            .test_workspace()
            .expect("external workspace holder");
        let old_workspace = Arc::downgrade(&external);

        let busy = crate::path_gate::top_level(api_storage_reset(
            State(state.clone()),
            Json(ResetBody {
                mode: ResetModeView::Workspace,
            }),
        ))
        .await;

        assert_eq!(busy.status(), StatusCode::CONFLICT);
        assert_eq!(busy.headers().get(RETRY_AFTER).unwrap(), "1");
        let restored = state
            .workspace
            .test_workspace()
            .expect("restored workspace");
        assert!(Arc::ptr_eq(&external, &restored));
        drop(restored);
        drop(external);

        // Restoring the busy cell planted a fresh indexer, and its detached
        // tokio tasks hold workspace clones until they wind down. A retry
        // that lands inside that window drains out and answers Busy again,
        // which is the documented contract the `Retry-After` above states.
        // Retry like a client instead of assuming one attempt is enough.
        let mut success = crate::path_gate::top_level(api_storage_reset(
            State(state.clone()),
            Json(ResetBody {
                mode: ResetModeView::Workspace,
            }),
        ))
        .await;
        for _ in 0..10 {
            if success.status() == StatusCode::OK {
                break;
            }
            assert_eq!(success.status(), StatusCode::CONFLICT);
            tokio::time::sleep(Duration::from_millis(50)).await;
            success = crate::path_gate::top_level(api_storage_reset(
                State(state.clone()),
                Json(ResetBody {
                    mode: ResetModeView::Workspace,
                }),
            ))
            .await;
        }

        assert_eq!(success.status(), StatusCode::OK);
        assert!(
            old_workspace.upgrade().is_none(),
            "the successful retry must replace the old workspace generation"
        );
        state
            .workspace
            .test_workspace()
            .expect("new workspace generation");
    }

    /// A view kept across a reset pins its workspace, so the reset answers
    /// busy and puts that workspace back, with a fresh indexer and in the
    /// generation its first root fence began. The kept view pins the very
    /// workspace the cell holds again and is still not current: each trusted
    /// read through it answers as the cell's busy refusal does, where the
    /// same reads answered before the reset and answer on a view taken after
    /// it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_view_kept_across_a_busy_reset_is_not_current_for_the_workspace_put_back() {
        use crate::path_gate::read::{ReadRefused, WorkspaceReadView};
        use crate::state::StateAccessError;

        /// What `view` answers: (the draft store's warnings, the drafts
        /// list).
        fn reads(view: &WorkspaceReadView) -> (&'static str, &'static str) {
            let warnings = match view.workspace_warnings() {
                Ok(_) => "read",
                Err(StateAccessError::Busy) => "busy",
                Err(_) => "another refusal",
            };
            let drafts = match view.draft_rows() {
                Ok(_) => "read",
                Err(ReadRefused::Stale(StateAccessError::Busy)) => "busy",
                Err(_) => "another refusal",
            };
            (warnings, drafts)
        }

        let test = reset_test_state();
        let state = test.state.clone();
        let generation = state.workspace.gate.test_generation();
        let kept = state
            .workspace
            .read_view()
            .expect("a view before the reset");
        let before = reads(&kept);

        let busy = crate::path_gate::top_level(api_storage_reset(
            State(state.clone()),
            Json(ResetBody {
                mode: ResetModeView::Workspace,
            }),
        ))
        .await;
        assert_eq!(busy.status(), StatusCode::CONFLICT);

        let restored = state
            .workspace
            .test_workspace()
            .expect("restored workspace");
        let fresh = state.workspace.read_view().expect("a view after the reset");
        assert_eq!(
            (
                before,
                kept.test_same_workspace(&restored),
                state.workspace.gate.test_generation() - generation,
                reads(&kept),
                fresh.test_same_workspace(&restored),
                reads(&fresh),
            ),
            (
                ("read", "read"),
                true,
                1,
                ("busy", "busy"),
                true,
                ("read", "read")
            ),
            "(the kept view's reads before the reset, the kept view pins the workspace put \
             back, the generations the reset began, the kept view's reads after it, a new view \
             pins that workspace, the new view's reads)"
        );
    }

    /// How long a reference upgraded beside a route's drop is kept once the
    /// route has dropped its own and waits for the workspace's last owner.
    /// That wait is lengthened past any host's cost for the fixtures that
    /// let go, so this is well inside it however loaded the host is.
    #[cfg(unix)]
    const LATE_REFERENCE_HOLD: Duration = Duration::from_millis(150);

    /// The bound of each route wait that a late-owner fixture expects to
    /// end by an event rather than run out: far past what a loaded host
    /// takes, so the wait that does run out is only the one the fixture
    /// keeps at the route's own bound.
    #[cfg(unix)]
    const PAST_ANY_LOAD: Duration = Duration::from_secs(30);

    /// How long a pin waits for its route at the session close, and for
    /// anything else the route does by itself. A route that answers before
    /// it gets there never opens the gate, so the wait ends on the route's
    /// answer or here and never on the gate alone. It outlasts every route
    /// wait, lengthened or not, so a route that runs one out still answers
    /// inside it; a green run never reaches it.
    #[cfg(unix)]
    const SESSION_CLOSE_WAIT: Duration = Duration::from_secs(60);

    /// What a route answered beside a late reference, and what its cell holds
    /// once it has answered: whether that is the workspace the route started
    /// with, or why it holds none.
    #[cfg(unix)]
    #[derive(Debug)]
    struct BesideALateReference {
        status: StatusCode,
        /// The answer body's `error`, when it has one.
        error: Option<String>,
        retry_after: Option<String>,
        same_workspace: Result<bool, crate::state::StateAccessError>,
    }

    #[cfg(unix)]
    impl BesideALateReference {
        /// Whether the route answered busy, which a 409 alone does not tell
        /// from chan-workspace's refusal over another process's lock. Busy
        /// names itself in the body on both routes; the reset's also asks
        /// for a retry in a second, and the import's carries no header.
        fn answered_busy(&self, import: bool) -> bool {
            self.status == StatusCode::CONFLICT
                && self
                    .error
                    .as_deref()
                    .is_some_and(|error| error.starts_with("workspace busy:"))
                && (import || self.retry_after.as_deref() == Some("1"))
        }
    }

    /// What the owner of a late reference does with it.
    #[cfg(unix)]
    #[derive(Clone, Copy)]
    enum LateOwner {
        /// Lets go `LATE_REFERENCE_HOLD` after the route has dropped its own.
        LetsGoSoon,
        /// Lets go only once the route has answered.
        OutlastsTheRoute,
        /// Its drop holds the writer lock until the route observes it held.
        DropHeldUntilLockWait,
        /// Its drop holds the writer lock until the route's reopen is
        /// refused over it, after the route's own operation was.
        DropHeldUntilReopenRefused,
    }

    /// A workspace drops its driver after its index and before its writer
    /// lock, so this driver's drop holds the lock with no strong reference
    /// left, until the route releases it or the wait runs out.
    #[cfg(unix)]
    struct SlowDrop {
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        timed_out: Arc<std::sync::atomic::AtomicBool>,
    }

    #[cfg(unix)]
    impl chan_workspace::RecoveryDriver for SlowDrop {
        fn wake(&self, _: chan_workspace::WorkspaceGeneration) {}
    }

    #[cfg(unix)]
    impl Drop for SlowDrop {
        fn drop(&mut self) {
            if self
                .release
                .get_mut()
                .unwrap()
                .recv_timeout(SESSION_CLOSE_WAIT)
                .is_err()
            {
                self.timed_out
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }

    /// Answers a reset or an import beside a reference that another owner
    /// upgrades once the route has counted its own down to one and before it
    /// drops it. Another thread lets that reference go as `owner` says.
    #[cfg(unix)]
    async fn answer_beside_a_late_reference(
        import: bool,
        owner: LateOwner,
    ) -> BesideALateReference {
        let test = reset_test_state();
        let state = test.state.clone();
        let archive_dir = tempfile::tempdir().unwrap();
        let archive = import.then(|| {
            let path = archive_dir.path().join("metadata.tar.zst");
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
            std::fs::read(path).unwrap()
        });
        let started_with = Arc::downgrade(&state.workspace.test_workspace().unwrap());
        let route_bound = if import {
            super::super::metadata::IMPORT_DRAIN_DEADLINE
        } else {
            RESET_DRAIN_DEADLINE
        };
        let lengthened = super::super::metadata::TestWaitBounds {
            drain: Some(PAST_ANY_LOAD),
            owners: Some(PAST_ANY_LOAD),
            lock: Some(PAST_ANY_LOAD),
            reopen: Some(PAST_ANY_LOAD),
        };
        // Only the wait the owner outlasts runs at the bound the route
        // passes for it.
        let bounds = match owner {
            LateOwner::LetsGoSoon | LateOwner::DropHeldUntilLockWait => lengthened,
            LateOwner::OutlastsTheRoute => super::super::metadata::TestWaitBounds {
                owners: None,
                ..lengthened
            },
            LateOwner::DropHeldUntilReopenRefused => super::super::metadata::TestWaitBounds {
                lock: None,
                ..lengthened
            },
        };
        let lock_dir = started_with.upgrade().unwrap().paths().lock.clone();
        super::super::metadata::set_test_wait_bounds(&lock_dir, bounds);
        // The session close runs between the route's count and its drop.
        let (counted, at_the_close) = tokio::sync::oneshot::channel();
        let (go_on, gone_on) = std::sync::mpsc::channel();
        install_test_session_close_gate(&state.workspace.root, counted, gone_on);
        let mut route = tokio::spawn({
            let state = state.clone();
            async move { session_operation(state, archive.as_deref()).await }
        });
        tokio::select! {
            reached = at_the_close => reached.expect("the gate fires or stays installed"),
            answer = &mut route => panic!(
                "the route answered {} before its session close",
                answer.unwrap().status()
            ),
            () = tokio::time::sleep(SESSION_CLOSE_WAIT) => panic!(
                "the route neither reached its session close nor answered \
                 within {SESSION_CLOSE_WAIT:?}"
            ),
        }
        let late = started_with
            .upgrade()
            .expect("the route holds its reference at the session close");
        let mut lock_observed = None;
        let mut drop_gate_timed_out = None;
        match owner {
            LateOwner::DropHeldUntilLockWait | LateOwner::DropHeldUntilReopenRefused => {
                let (release, wait_for_release) = std::sync::mpsc::channel();
                let (observed, wait_for_observation) = tokio::sync::oneshot::channel();
                let timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
                late.set_recovery_driver(Arc::new(SlowDrop {
                    release: std::sync::Mutex::new(wait_for_release),
                    timed_out: timed_out.clone(),
                }));
                let hook = move || {
                    observed.send(()).expect("held-lock observation receiver");
                    release.send(()).expect("slow-drop release receiver");
                };
                let released_at = if matches!(owner, LateOwner::DropHeldUntilLockWait) {
                    super::super::metadata::on_test_lock_wait(&late.paths().lock, hook);
                    "its wait for the held lock"
                } else {
                    super::super::metadata::on_test_reopen_refused(&late.paths().lock, hook);
                    "its reopen refused over the held lock"
                };
                lock_observed = Some((wait_for_observation, released_at));
                drop_gate_timed_out = Some((timed_out, released_at));
            }
            LateOwner::LetsGoSoon | LateOwner::OutlastsTheRoute => {}
        }
        let (answered, route_answered) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn({
            let started_with = started_with.clone();
            move || {
                // Let go only as the workspace's last owner, so its drop
                // runs here and not inside the route's own. A route that
                // answered without letting its own go has nothing left to
                // wait for: let go then, and its answer says what it did.
                let as_the_last_owner = || {
                    let dropped_by = Instant::now() + SESSION_CLOSE_WAIT;
                    while started_with.strong_count() > 1 {
                        if matches!(
                            route_answered.try_recv(),
                            Err(std::sync::mpsc::TryRecvError::Disconnected)
                        ) {
                            return;
                        }
                        assert!(
                            Instant::now() < dropped_by,
                            "the route kept its own reference past its session close"
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                };
                match owner {
                    LateOwner::LetsGoSoon => {
                        as_the_last_owner();
                        std::thread::sleep(LATE_REFERENCE_HOLD);
                    }
                    LateOwner::OutlastsTheRoute => {
                        // Returns when the sender is dropped, after the
                        // answer. A route that waits on this owner without a
                        // bound never answers: the panic lets go of it, so
                        // the route ends and the test reports this.
                        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                            route_answered.recv_timeout(SESSION_CLOSE_WAIT)
                        {
                            panic!(
                                "the route did not answer within {SESSION_CLOSE_WAIT:?} \
                                 while a late owner kept its workspace"
                            );
                        }
                    }
                    LateOwner::DropHeldUntilLockWait | LateOwner::DropHeldUntilReopenRefused => {
                        as_the_last_owner();
                    }
                }
                drop(late);
            }
        });
        go_on.send(()).unwrap();
        if let Some((lock_observed, released_at)) = lock_observed {
            tokio::select! {
                biased;
                reached = lock_observed => reached.expect("the held-lock hook stayed installed"),
                answer = &mut route => panic!(
                    "the route answered {} before {released_at} released its drop",
                    answer.unwrap().status()
                ),
                () = tokio::time::sleep(SESSION_CLOSE_WAIT) => panic!(
                    "the route neither reached {released_at} nor answered within \
                     {SESSION_CLOSE_WAIT:?}"
                ),
            }
        }
        let response = tokio::time::timeout(SESSION_CLOSE_WAIT, &mut route)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "the route did not answer within {SESSION_CLOSE_WAIT:?} of its session close"
                )
            })
            .unwrap();
        let status = response.status();
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the answer's body");
        let error = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|body| body.get("error")?.as_str().map(str::to_owned));
        let same_workspace = state
            .workspace
            .test_workspace()
            .map(|workspace| std::sync::Weak::ptr_eq(&started_with, &Arc::downgrade(&workspace)));
        drop(answered);
        if let Err(panic) = holder.join() {
            std::panic::resume_unwind(panic);
        }
        // The route's own bound stays under test for the waits this fixture
        // lengthens: each wait it made was passed that bound.
        let operation = if import { "import" } else { "reset" };
        let passed = super::super::metadata::test_waits_passed(&lock_dir);
        let waits: Vec<_> = passed.iter().map(|(wait, _)| *wait).collect();
        let expected = {
            use super::super::metadata::RouteWait::{Drain, Lock, Owners, Reopen};
            match owner {
                LateOwner::OutlastsTheRoute => vec![Drain, Owners, Lock],
                _ => vec![Drain, Owners, Lock, Reopen],
            }
        };
        assert_eq!(
            waits, expected,
            "the {operation} answered {status} after these waits for its workspace"
        );
        for (wait, bound) in passed {
            assert_eq!(
                bound, route_bound,
                "the {operation} passed its {wait:?} wait {bound:?}, not its own bound"
            );
        }
        if let Some((timed_out, released_at)) = drop_gate_timed_out {
            assert!(
                !timed_out.load(std::sync::atomic::Ordering::SeqCst),
                "the slow drop was not released by {released_at} within {SESSION_CLOSE_WAIT:?}"
            );
        }
        BesideALateReference {
            status,
            error,
            retry_after,
            same_workspace,
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_beside_a_reference_let_go_after_its_drop_completes() {
        let answer = answer_beside_a_late_reference(false, LateOwner::LetsGoSoon).await;
        assert!(
            answer.status == StatusCode::OK && matches!(answer.same_workspace, Ok(false)),
            "a reset beside a reference let go soon after its drop must complete \
             over a new workspace: {answer:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_beside_a_reference_let_go_after_its_drop_completes() {
        let answer = answer_beside_a_late_reference(true, LateOwner::LetsGoSoon).await;
        assert!(
            answer.status == StatusCode::OK && matches!(answer.same_workspace, Ok(false)),
            "an import beside a reference let go soon after its drop must complete \
             over a new workspace: {answer:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_beside_a_reference_kept_past_its_bound_answers_busy_over_its_workspace() {
        let answer = answer_beside_a_late_reference(false, LateOwner::OutlastsTheRoute).await;
        assert!(
            answer.answered_busy(false) && matches!(answer.same_workspace, Ok(true)),
            "a reset beside a reference kept past its bound must answer busy \
             over the workspace it started with: {answer:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_beside_a_reference_kept_past_its_bound_answers_busy_over_its_workspace() {
        let answer = answer_beside_a_late_reference(true, LateOwner::OutlastsTheRoute).await;
        assert!(
            answer.answered_busy(true) && matches!(answer.same_workspace, Ok(true)),
            "an import beside a reference kept past its bound must answer busy \
             over the workspace it started with: {answer:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_beside_a_last_owner_drop_waits_for_the_lock_and_completes() {
        let answer = answer_beside_a_late_reference(false, LateOwner::DropHeldUntilLockWait).await;
        assert!(
            answer.status == StatusCode::OK && matches!(answer.same_workspace, Ok(false)),
            "a reset beside a last-owner drop must wait for the lock and \
             complete over a new workspace: {answer:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_beside_a_last_owner_drop_waits_for_the_lock_and_completes() {
        let answer = answer_beside_a_late_reference(true, LateOwner::DropHeldUntilLockWait).await;
        assert!(
            answer.status == StatusCode::OK && matches!(answer.same_workspace, Ok(false)),
            "an import beside a last-owner drop must wait for the lock and \
             complete over a new workspace: {answer:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_beside_a_drop_that_outlasts_its_wait_for_the_lock_answers_busy_with_a_cell() {
        let answer =
            answer_beside_a_late_reference(false, LateOwner::DropHeldUntilReopenRefused).await;
        assert!(
            answer.answered_busy(false) && matches!(answer.same_workspace, Ok(false)),
            "a reset whose workspace is still dropping when its wait for the lock ends \
             must answer busy over a reopened workspace: {answer:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_beside_a_drop_that_outlasts_its_wait_for_the_lock_answers_busy_with_a_cell()
    {
        let answer =
            answer_beside_a_late_reference(true, LateOwner::DropHeldUntilReopenRefused).await;
        assert!(
            answer.answered_busy(true) && matches!(answer.same_workspace, Ok(false)),
            "an import whose workspace is still dropping when its wait for the lock ends \
             must answer busy over a reopened workspace: {answer:?}"
        );
    }

    /// Stands in for another process that takes the workspace's writer lock
    /// once the reset has let its workspace go and seen the lock free: as
    /// the reset asks chan-workspace for its wipe, which is then refused, or
    /// once the wipe is done.
    #[cfg(unix)]
    struct BesideAnotherProcess {
        lock: std::sync::Mutex<Option<chan_workspace::lock::WorkspaceLock>>,
        refuses_the_reset: bool,
        lets_go: LetsGo,
        open_calls: AtomicUsize,
        first_open: std::sync::Mutex<Option<Instant>>,
        reset_ended: std::sync::Mutex<Option<Instant>>,
    }

    #[cfg(unix)]
    impl BesideAnotherProcess {
        fn that_refuses_the_reset(lets_go: LetsGo) -> Arc<Self> {
            Self::new(true, lets_go)
        }

        fn that_locks_once_the_reset_is_done(lets_go: LetsGo) -> Arc<Self> {
            Self::new(false, lets_go)
        }

        fn new(refuses_the_reset: bool, lets_go: LetsGo) -> Arc<Self> {
            Arc::new(Self {
                lock: std::sync::Mutex::new(None),
                refuses_the_reset,
                lets_go,
                open_calls: AtomicUsize::new(0),
                first_open: std::sync::Mutex::new(None),
                reset_ended: std::sync::Mutex::new(None),
            })
        }

        fn take_the_lock(&self, tenant: &TenantWorkspace) {
            *self.lock.lock().unwrap() =
                Some(another_processes_lock(&tenant.library, &tenant.root));
        }
    }

    #[cfg(unix)]
    impl ResetWorkspaceOps for BesideAnotherProcess {
        fn reset_workspace(
            &self,
            tenant: &TenantWorkspace,
            mode: ResetMode,
        ) -> chan_workspace::Result<ResetReport> {
            let reset = if self.refuses_the_reset {
                self.take_the_lock(tenant);
                tenant.library.reset_workspace(&tenant.root, mode)
            } else {
                tenant
                    .library
                    .reset_workspace(&tenant.root, mode)
                    .inspect(|_| self.take_the_lock(tenant))
            };
            *self.reset_ended.lock().unwrap() = Some(Instant::now());
            reset
        }

        fn open_workspace(
            &self,
            tenant: &TenantWorkspace,
        ) -> chan_workspace::Result<Arc<Workspace>> {
            let open_calls = self.open_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let first_open = *self
                .first_open
                .lock()
                .unwrap()
                .get_or_insert_with(Instant::now);
            let lets_go = self
                .lets_go
                .at(open_calls, first_open.elapsed(), RESET_DRAIN_DEADLINE);
            if lets_go {
                self.lock.lock().unwrap().take();
            }
            tenant.library.open_workspace(&tenant.root)
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_refused_over_another_processes_lock_answers_that_lock() {
        let test = reset_test_state();
        let ops = BesideAnotherProcess::that_refuses_the_reset(LetsGo::AtOpen(1));

        let result = perform_reset_with(
            &test.state,
            ResetMode::State,
            Arc::clone(&ops),
            test.state.workspace.gate.test_generation(),
        )
        .await;

        assert!(
            matches!(
                result,
                Err(ResetError::Core(chan_workspace::ChanError::WorkspaceLocked))
            ),
            "a reset refused over another process's lock must answer that lock: {:?}",
            result.as_ref().err()
        );
        test.state
            .workspace
            .test_workspace()
            .expect("the reopen after the other process let go fills the cell");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_refused_over_a_lock_let_go_inside_its_reopens_bound_fills_its_cell() {
        let test = reset_test_state();
        let ops = BesideAnotherProcess::that_refuses_the_reset(LetsGo::AtOpen(3));

        let result = perform_reset_with(
            &test.state,
            ResetMode::State,
            Arc::clone(&ops),
            test.state.workspace.gate.test_generation(),
        )
        .await;

        assert!(
            matches!(
                result,
                Err(ResetError::Core(chan_workspace::ChanError::WorkspaceLocked))
            ),
            "a reset refused over another process's lock must answer that lock: {:?}",
            result.as_ref().err()
        );
        assert!(
            test.state.workspace.test_workspace().is_ok(),
            "a reset left its cell empty beside a lock that was let go inside its reopen's bound: {:?}",
            test.state.workspace.test_workspace().err()
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_done_beside_a_lock_let_go_at_its_second_reopen_answers_success() {
        let test = reset_test_state();
        let ops = BesideAnotherProcess::that_locks_once_the_reset_is_done(LetsGo::AtOpen(2));

        let result = perform_reset_with(
            &test.state,
            ResetMode::State,
            Arc::clone(&ops),
            test.state.workspace.gate.test_generation(),
        )
        .await;

        assert!(
            result.is_ok(),
            "a reset that was done must answer success over the workspace it reopened: {:?}",
            result.as_ref().err()
        );
        test.state
            .workspace
            .test_workspace()
            .expect("the reopen after the other process let go fills the cell");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_done_beside_a_lock_let_go_inside_its_reopens_bound_answers_success() {
        let test = reset_test_state();
        let ops = BesideAnotherProcess::that_locks_once_the_reset_is_done(LetsGo::AtOpen(3));

        let result = perform_reset_with(
            &test.state,
            ResetMode::State,
            Arc::clone(&ops),
            test.state.workspace.gate.test_generation(),
        )
        .await;

        assert!(
            result.is_ok(),
            "a reset that was done must answer success over the workspace it reopened: {:?}",
            result.as_ref().err()
        );
        test.state
            .workspace
            .test_workspace()
            .expect("the reopen after the other process let go fills the cell");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_beside_a_lock_held_past_its_reopens_bound_answers_that_lock_and_reopens_later()
    {
        let test = reset_test_state();
        let ops = BesideAnotherProcess::that_refuses_the_reset(LetsGo::PastTheBound);

        let result = perform_reset_with(
            &test.state,
            ResetMode::State,
            Arc::clone(&ops),
            test.state.workspace.gate.test_generation(),
        )
        .await;

        // Timed from the end of the reset, which the route's reopen follows:
        // the reopen starts its bound after that end, and before its first
        // ask for the workspace, a job the blocking pool may pick up late.
        // The waits the route makes before its reset are no part of the
        // reopen's bound.
        let took = ops
            .reset_ended
            .lock()
            .unwrap()
            .expect("the reset ran")
            .elapsed();
        assert!(
            matches!(
                result,
                Err(ResetError::Core(chan_workspace::ChanError::WorkspaceLocked))
            ),
            "a reset beside a lock held past its reopen's bound must answer that lock: {:?}",
            result.as_ref().err()
        );
        assert!(
            took >= RESET_DRAIN_DEADLINE,
            "the reset gave up on another process's lock after {took:?}, inside its \
             reopen's bound of {RESET_DRAIN_DEADLINE:?}"
        );
        // Until the other process lets go, a request is told to come back;
        // once it has, the tenant's own ask fills the cell.
        let meanwhile = err_state(
            &test
                .state
                .workspace
                .test_workspace()
                .expect_err("no workspace while the other process holds the lock"),
        );
        let filled = tokio::time::timeout(RESET_DRAIN_DEADLINE * 10, async {
            while test.state.workspace.test_workspace().is_err() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .is_ok();
        assert_eq!(
            (
                meanwhile.status(),
                meanwhile.headers().get(RETRY_AFTER).is_some(),
                filled
            ),
            (StatusCode::SERVICE_UNAVAILABLE, true, true),
            "(the answer meanwhile, Retry-After, the cell filled once the lock was let go)"
        );
    }

    fn terminal(state: &AppState) -> crate::terminal_sessions::AttachHandle {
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

    async fn reset(state: &Arc<AppState>, mode: ResetModeView) -> (StatusCode, serde_json::Value) {
        let response = crate::path_gate::top_level(api_storage_reset(
            State(state.clone()),
            Json(ResetBody { mode }),
        ))
        .await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    /// An Everything reset wipes the recovery records. With a document in
    /// conflict, whose text no flush can write, it refuses with the path
    /// named and closes nothing: the session, the terminal and the cell are
    /// as they were.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_over_unwritten_text_and_closes_nothing() {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("live.md", "base").unwrap();
        let mut doc = state
            .workspace
            .docs
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let mut frames = doc.take_frames();
        workspace.write_text("live.md", "disk").unwrap();
        let stat = workspace.stat("live.md").unwrap();
        doc.session().test_force_conflict("disk".into(), &stat);
        let terminal = terminal(&state);
        drop(workspace);

        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "unsaved_documents");
        assert_eq!(body["paths"], serde_json::json!(["live.md"]));
        assert!(state.workspace.docs.get("live.md").is_some());
        assert!(state
            .terminal_sessions
            .roster()
            .iter()
            .any(|entry| entry.id == terminal.id()));
        assert!(
            state.workspace.test_workspace().is_ok(),
            "the cell is restored"
        );
        assert!(!std::iter::from_fn(|| frames.try_recv().ok()).any(|frame| {
            serde_json::from_str::<serde_json::Value>(&frame).unwrap()["type"] == "closed"
        }));
    }

    /// A workspace-mode reset whose close cannot take a document, its path
    /// taken by another holder as the record pass lets it go, answers busy
    /// and closes no terminal: the busy answer comes before the terminals'
    /// close. The terminal roster is what it was, and the document's session
    /// is open in its registry.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_whose_close_meets_a_held_path_answers_busy_and_closes_no_terminal() {
        let bound = Duration::from_secs(10);
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let mut doc = state
            .workspace
            .docs
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let _frames = doc.take_frames();
        let terminal = terminal(&state);
        let roster = |state: &AppState| -> Vec<String> {
            state
                .terminal_sessions
                .roster()
                .into_iter()
                .map(|entry| entry.id)
                .collect()
        };
        let before = roster(&state);
        assert!(
            before.iter().any(|id| id == terminal.id()),
            "fixture: the terminal is open"
        );
        drop(workspace);
        let (entered, at_record) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        doc.session()
            .test_hold_next_record(crate::path_gate::doc_sessions::RecordGate {
                entered,
                release: released,
            });
        let resetting = {
            let state = state.clone();
            tokio::spawn(async move { reset(&state, ResetModeView::Workspace).await })
        };
        tokio::time::timeout(bound, at_record)
            .await
            .expect("fixture: the record pass reaches the document")
            .unwrap();
        // Queued behind the record pass's admission, a holder takes the
        // path's key as the pass lets it go, so the close meets it held.
        let behind = tokio::spawn({
            let gate = Arc::clone(&state.workspace.gate);
            async move { gate.test_hold_key("live.md").await }
        });
        tokio::time::timeout(bound, async {
            while state.workspace.gate.test_users("live.md") < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fixture: the holder waits behind the record pass");
        let _ = release.send(());
        let key = tokio::time::timeout(bound, behind)
            .await
            .expect("fixture: the holder takes the path")
            .unwrap();
        let (status, body) = tokio::time::timeout(bound, resetting)
            .await
            .expect("the reset answers")
            .unwrap();
        drop(key);
        assert_eq!(
            (
                status,
                roster(&state) == before,
                state.workspace.docs.get("live.md").is_some(),
            ),
            (StatusCode::CONFLICT, true, true),
            "(the reset's answer, the terminal roster as it was, the document's session open): \
             {body}"
        );
    }

    /// A page's push during an Everything reset, here as it reaches its
    /// close, is refused, for a document and a drawing alike: nothing enters
    /// the sessions the closing flush finds written, so the close loses
    /// nothing, and the page keeps its edit to send again after the reset.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_push_during_an_everything_reset_is_refused() {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let board = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        workspace.write_text("live.excalidraw", board).unwrap();
        let mut doc = state
            .workspace
            .docs
            .attach(&workspace, "live.md", "window", None)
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
        let resetting = {
            let state = state.clone();
            tokio::spawn(async move { reset(&state, ResetModeView::Everything).await })
        };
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
                    changes: serde_json::from_value(serde_json::json!([3, [0, "Y"]])).unwrap(),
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
        let (status, body) = resetting.await.unwrap();
        assert_eq!(
            (pushed.is_err(), drawn.is_err(), held),
            (true, true, ("one".to_string(), 0)),
            "the pushes answered {pushed:?} and {drawn:?}"
        );
        // Nothing unwritten: the reset is not refused for text.
        assert_ne!(body["code"], "unsaved_documents", "{status}: {body}");
    }

    /// Text a session holds unwritten when the reset closes (set on the
    /// session here, past the freeze no page's push gets through), with a
    /// closing flush that cannot write it, refuses the reset with nothing
    /// changed: the same session in its registry, open, with its text; the
    /// terminals open; its record on disk.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_whose_closing_flush_fails_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let doc = {
            let mut doc = state
                .workspace
                .docs
                .attach(&workspace, "live.md", "window", None)
                .await
                .unwrap();
            let _ = doc.take_frames();
            doc
        };
        let terminal = terminal(&state);
        let file = workspace.root().join("live.md");
        let record = workspace
            .paths()
            .editor_sessions
            .join("v1/documents/live.md.json");
        drop(workspace);
        let (entered, at_close) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        install_test_session_close_gate(&state.workspace.root, entered, released);
        let resetting = {
            let state = state.clone();
            tokio::spawn(async move { reset(&state, ResetModeView::Everything).await })
        };
        at_close.await.unwrap();
        doc.session().apply_replace("c1", "oneY").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        release.send(()).unwrap();
        let (status, body) = resetting.await.unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["paths"], serde_json::json!(["live.md"]));
        let kept = state
            .workspace
            .docs
            .get("live.md")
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
            (true, "oneY", true, true),
            "(same session, its text, terminal open, record on disk)"
        );
    }

    /// A workspace-mode reset closes every session too, so a push during it
    /// is refused as during an Everything reset: nothing enters a session
    /// between its closing flush and its close.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_push_during_a_workspace_reset_is_refused() {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let board = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        workspace.write_text("live.excalidraw", board).unwrap();
        let mut doc = state
            .workspace
            .docs
            .attach(&workspace, "live.md", "window", None)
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
        let resetting = {
            let state = state.clone();
            tokio::spawn(async move { reset(&state, ResetModeView::Workspace).await })
        };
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
                    changes: serde_json::from_value(serde_json::json!([3, [0, "Y"]])).unwrap(),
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
        let (status, body) = resetting.await.unwrap();
        assert_eq!(
            (pushed.is_err(), drawn.is_err(), held),
            (true, true, ("one".to_string(), 0)),
            "the pushes answered {pushed:?} and {drawn:?}"
        );
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// A workspace-mode reset closes every session, and keeps open one whose
    /// text reached neither its file nor its record (a read-only folder and a
    /// read-only record directory): that session stays in its registry with
    /// its text and hears no `closed`. Its attachment is of the generation
    /// the reset's first root fence left, so the next edit is refused as
    /// resetting, before the read-only record directory is tried.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_workspace_reset_keeps_a_session_whose_text_reached_neither_its_file_nor_its_record()
    {
        use std::os::unix::fs::PermissionsExt;
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let mut doc = state
            .workspace
            .docs
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let mut frames = doc.take_frames();
        let update = |at: u64, text: &str| crate::path_gate::doc_sessions::changes::UpdateJson {
            client_id: "c1".into(),
            changes: serde_json::from_value(serde_json::json!([at, [0, text]])).unwrap(),
        };
        doc.session().apply_replace("c1", "oneY").unwrap();
        let records = workspace.paths().editor_sessions.join("v1/documents");
        std::fs::create_dir_all(&records).unwrap();
        drop(workspace);
        let root = state.workspace.root.clone();
        let mode = |dir: &std::path::Path, mode| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(&root, 0o555);
        mode(&records, 0o555);
        let privileged = std::fs::write(root.join("probe"), b"").is_ok()
            || std::fs::write(records.join("probe"), b"").is_ok();
        let (status, body) = reset(&state, ResetModeView::Workspace).await;
        let kept = state
            .workspace
            .docs
            .get("live.md")
            .map(|session| session.http_read_view().content);
        let closed = std::iter::from_fn(|| frames.try_recv().ok()).any(|frame| {
            serde_json::from_str::<serde_json::Value>(&frame).unwrap()["type"] == "closed"
        });
        let pushed = doc
            .push(
                match state.workspace.test_workspace() {
                    Ok(ref workspace) => Ok(workspace),
                    Err(e) => Err(e),
                },
                1,
                None,
                vec![update(4, "Z")],
            )
            .await;
        mode(&root, 0o755);
        mode(&records, 0o755);
        if privileged {
            eprintln!("SKIPPED: this process writes into a 0o555 directory");
            return;
        }
        assert_eq!(
            (
                kept.as_deref(),
                closed,
                matches!(
                    pushed,
                    Err(crate::path_gate::doc_sessions::PushError::Resetting)
                )
            ),
            (Some("oneY"), false, true),
            "(the kept text, closed, the next edit refused resetting) after {status}: {body}; \
             the push answered {pushed:?}"
        );
    }

    /// A session a workspace-mode reset kept open, its text having reached
    /// neither its file nor its record, refuses its next edit once the
    /// folder and the record directory are writable again: its attachment
    /// is of the generation the reset's first root fence left, so the edit
    /// takes nothing into the reopened workspace's store. The session keeps
    /// its text, and the store holds no record and no journal of the path.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_a_workspace_reset_kept_refuses_its_next_push() {
        use std::os::unix::fs::PermissionsExt;
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let mut doc = state
            .workspace
            .docs
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let _frames = doc.take_frames();
        doc.session().apply_replace("c1", "oneY").unwrap();
        let records = workspace.paths().editor_sessions.join("v1/documents");
        std::fs::create_dir_all(&records).unwrap();
        drop(workspace);
        let root = state.workspace.root.clone();
        let mode = |dir: &std::path::Path, mode| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(&root, 0o555);
        mode(&records, 0o555);
        let privileged = std::fs::write(root.join("probe"), b"").is_ok()
            || std::fs::write(records.join("probe"), b"").is_ok();
        let (status, body) = reset(&state, ResetModeView::Workspace).await;
        mode(&root, 0o755);
        mode(&records, 0o755);
        if privileged {
            eprintln!("SKIPPED: this process writes into a 0o555 directory");
            return;
        }
        let pushed = doc
            .push(
                match state.workspace.test_workspace() {
                    Ok(ref workspace) => Ok(workspace),
                    Err(e) => Err(e),
                },
                1,
                None,
                vec![crate::path_gate::doc_sessions::changes::UpdateJson {
                    client_id: "c1".into(),
                    changes: serde_json::from_value(serde_json::json!([4, [0, "Z"]])).unwrap(),
                }],
            )
            .await;
        let kept = state
            .workspace
            .docs
            .get("live.md")
            .map(|session| session.http_read_view().content);
        let stored = ["live.md.json", "live.md.journal"]
            .iter()
            .any(|name| records.join(name).exists());
        assert_eq!(
            (
                matches!(
                    pushed,
                    Err(crate::path_gate::doc_sessions::PushError::Resetting)
                ),
                kept.as_deref(),
                stored
            ),
            (true, Some("oneY"), false),
            "(the next edit refused resetting, the kept text, a record or a journal of the \
             path) after {status}: {body}; the push answered {pushed:?}"
        );
    }

    /// Reset ops that leave files in the recovery store after the reset's
    /// scan and before its wipe, as another process's writes meanwhile
    /// would: each a store-relative name and its bytes.
    struct BesideLateFiles(Vec<(&'static str, Vec<u8>)>);

    impl ResetWorkspaceOps for BesideLateFiles {
        fn reset_workspace(
            &self,
            tenant: &TenantWorkspace,
            mode: ResetMode,
        ) -> chan_workspace::Result<ResetReport> {
            let store = tenant
                .library
                .workspace_paths_for(&tenant.root)
                .unwrap()
                .editor_sessions;
            for (name, bytes) in &self.0 {
                let at = store.join(name);
                std::fs::create_dir_all(at.parent().unwrap()).unwrap();
                std::fs::write(&at, bytes).unwrap();
            }
            tenant.library.reset_workspace(&tenant.root, mode)
        }

        fn open_workspace(
            &self,
            tenant: &TenantWorkspace,
        ) -> chan_workspace::Result<Arc<Workspace>> {
            tenant.library.open_workspace(&tenant.root)
        }
    }

    /// The bytes of a dirty record of the document at `path`, holding text
    /// its file lacks.
    fn late_record(path: &str) -> Vec<u8> {
        use crate::path_gate::doc_sessions::recovery::{
            RecoveryAuthority, RecoveryBaseline, RecoveryKind, RecoveryRecord, RecoveryState,
        };
        let record = RecoveryRecord::new(
            RecoveryKind::Document,
            path.into(),
            RecoveryAuthority {
                content: "late text".into(),
                version: 1,
                write_budget: 1024,
                flushed_mtime_ns: None,
            },
            RecoveryBaseline {
                content: String::new(),
                content_hash: crate::disk_echo::content_hash(""),
                mtime_ns: None,
                authority_version: 0,
            },
            RecoveryState::Dirty,
        );
        serde_json::to_vec(&record).unwrap()
    }

    /// An Everything reset of `state` whose guard at the wipe refuses over
    /// `files`, left in the store after its scan: the refusal, its status
    /// and its body.
    async fn reset_refused_at_its_wipe_over(
        state: &Arc<AppState>,
        files: Vec<(&'static str, Vec<u8>)>,
    ) -> (ResetError, StatusCode, serde_json::Value) {
        let refused = perform_reset_with(
            state,
            ResetMode::Everything,
            Arc::new(BesideLateFiles(files)),
            state.workspace.gate.test_generation(),
        )
        .await;
        let error = refused.expect_err("the guard at the wipe refuses over the late files");
        let response = err_from_reset(&error);
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        (error, status, body)
    }

    /// A reset whose guard at the wipe refuses over a record that reached
    /// the store after its scan, for a file that is gone, names the draft its
    /// reopen keeps that text in, as its scan's refusal does: the 409 says
    /// where the text is now.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_refused_at_its_wipe_names_the_draft_its_reopen_made() {
        let test = reset_test_state();
        let state = test.state.clone();
        let (_, status, body) = reset_refused_at_its_wipe_over(
            &state,
            vec![("v1/documents/gone.md.json", late_record("gone.md"))],
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["drafts"],
            serde_json::json!([{ "path": "gone.md", "draft": "recovered-gone.md" }]),
            "{body}"
        );
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|sentence| sentence.contains("recovered-gone.md")),
            "{body}"
        );
    }

    /// A reset refused at its wipe over a document's files names the
    /// document once, in its `paths` and in the guard's words, whether the
    /// store holds its record and its journal or only a journal set aside,
    /// and its words list the file set aside to remove, by its full path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_refused_at_its_wipe_names_a_document_once_whatever_files_of_it_are_held() {
        let journal = chan_workspace::journal_frames::MAGIC.to_vec();
        let cases = [
            (
                "a live pair",
                vec![
                    ("v1/documents/gone.md.json", late_record("gone.md")),
                    ("v1/documents/gone.md.journal", journal.clone()),
                ],
            ),
            (
                "a journal set aside alone",
                vec![("unusable/documents/gone.md.journal", journal)],
            ),
        ];
        for (case, files) in cases {
            let test = reset_test_state();
            let state = test.state.clone();
            let store = state
                .workspace
                .library
                .workspace_paths_for(&state.workspace.root)
                .unwrap()
                .editor_sessions;
            let mut names: Vec<&str> = files.iter().map(|(name, _)| *name).collect();
            names.sort_unstable();
            let aside: Vec<String> = names
                .iter()
                .filter(|name| name.starts_with("unusable/"))
                .map(|name| store.join(name).display().to_string())
                .collect();
            let (error, status, body) = reset_refused_at_its_wipe_over(&state, files).await;
            let ResetError::Held(guard, _) = &error else {
                panic!("{case}: the reset was not refused by the guard: {body}");
            };
            let guard = guard.to_string();
            let sentence = body["error"].as_str().unwrap_or_default();
            assert_eq!(
                (
                    status,
                    body["paths"].clone(),
                    body["records"].clone(),
                    guard.matches("gone.md").count(),
                ),
                (
                    StatusCode::CONFLICT,
                    serde_json::json!(["gone.md"]),
                    serde_json::json!(names),
                    1,
                ),
                "{case}: (the status, the paths, the records, how often the guard's words name \
                 the document): {body}"
            );
            assert!(
                sentence.contains(&guard)
                    && aside
                        .iter()
                        .all(|file| sentence.matches(file.as_str()).count() == 1),
                "{case}: the words do not carry the guard's or list {aside:?}: {sentence}"
            );
        }
    }

    /// Leave `changes` to `path` confirmed and recorded but not written, as a
    /// process that ended before its flush leaves them: a record no session
    /// of `state` holds.
    async fn leave_dirty_record(state: &AppState, path: &str, changes: serde_json::Value) {
        let workspace = state.workspace.test_workspace().unwrap();
        let before = Arc::new(crate::path_gate::doc_sessions::DocRegistry::new());
        let mut page = before
            .attach(&workspace, path, "w-before", None)
            .await
            .unwrap();
        let _frames = page.take_frames();
        page.push(
            Ok(&workspace),
            0,
            None,
            vec![crate::path_gate::doc_sessions::changes::UpdateJson {
                client_id: "c1".into(),
                changes: serde_json::from_value(changes).unwrap(),
            }],
        )
        .await
        .unwrap();
        before
            .flush_pass(&workspace, &crate::self_writes::SelfWrites::new())
            .await;
        assert!(record_of(state, path).is_file(), "the record was left");
    }

    fn record_of(state: &AppState, path: &str) -> std::path::PathBuf {
        state
            .workspace
            .test_workspace()
            .unwrap()
            .paths()
            .editor_sessions
            .join(format!("v1/documents/{path}.json"))
    }

    /// A record no session holds, whose file the reset can look at (one a
    /// previous process left after this one opened the workspace), is loaded
    /// by an Everything reset before it wipes the records, and its text is
    /// written: the reset then goes ahead, and the text is on disk.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_writes_a_record_it_can_load_before_it_wipes() {
        let test = reset_test_state();
        let state = test.state.clone();
        state
            .workspace
            .test_workspace()
            .unwrap()
            .write_text("a.md", "hello")
            .unwrap();
        leave_dirty_record(&state, "a.md", serde_json::json!([5, [0, "Y"]])).await;
        let file = state.workspace.root.join("a.md");

        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_ne!(body["code"], "unsaved_documents", "{status}: {body}");
        assert_eq!(std::fs::read_to_string(file).unwrap(), "helloY");
    }

    /// A record whose path is marked in its store, as a push's step refused
    /// once its I/O began marks it, is not loaded by an Everything reset:
    /// none of its text is written to the file, and the reset refuses,
    /// naming the path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_over_a_marked_path_and_writes_none_of_it() {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("a.md", "hello").unwrap();
        leave_dirty_record(&state, "a.md", serde_json::json!([5, [0, "Y"]])).await;
        drop(crate::path_gate::doc_sessions::recovery::ArmedMark::arm(
            &workspace, "a.md",
        ));
        drop(workspace);
        let file = state.workspace.root.join("a.md");

        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_eq!(
            (
                status,
                body["code"].clone(),
                body["paths"].clone(),
                std::fs::read_to_string(file).unwrap()
            ),
            (
                StatusCode::CONFLICT,
                serde_json::json!("unsaved_documents"),
                serde_json::json!(["a.md"]),
                "hello".to_string()
            ),
            "{body}"
        );
    }

    /// A record whose file the reset cannot look at (behind a directory it
    /// may not search), which no open could load, is text no session holds:
    /// an Everything reset refuses while it is there, naming its path, and
    /// wipes nothing. The reset's own scan refuses, before it closes
    /// anything: a session open on another file is still open. Once the file
    /// can be looked at, the reset loads the record, writes its text and
    /// goes ahead.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_over_a_record_it_cannot_load() {
        use std::os::unix::fs::PermissionsExt;
        let test = reset_test_state();
        let state = test.state.clone();
        state
            .workspace
            .test_workspace()
            .unwrap()
            .write_text("sub/a.md", "hello")
            .unwrap();
        leave_dirty_record(&state, "sub/a.md", serde_json::json!([5, [0, "Y"]])).await;
        let record = record_of(&state, "sub/a.md");
        let open = {
            let workspace = state.workspace.test_workspace().unwrap();
            workspace.write_text("b.md", "other").unwrap();
            let mut tab = state
                .workspace
                .docs
                .attach(&workspace, "b.md", "window", None)
                .await
                .unwrap();
            let _frames = tab.take_frames();
            Arc::clone(tab.session())
        };
        let sub = state.workspace.root.join("sub");
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read_dir(&sub).is_ok();
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        assert_eq!(
            (
                status,
                body["code"].clone(),
                body["paths"].clone(),
                record.is_file()
            ),
            (
                StatusCode::CONFLICT,
                serde_json::json!("unsaved_documents"),
                serde_json::json!(["sub/a.md"]),
                true
            ),
            "{body}"
        );
        assert!(
            state
                .workspace
                .docs
                .get("b.md")
                .is_some_and(|session| Arc::ptr_eq(&session, &open)),
            "the refusal closed the session open on another file: {body}"
        );
        assert!(
            state.workspace.test_workspace().is_ok(),
            "the cell is restored"
        );

        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_ne!(body["code"], "unsaved_documents", "{status}: {body}");
        assert_eq!(std::fs::read_to_string(sub.join("a.md")).unwrap(), "helloY");
    }

    /// A record the reset cannot read for an I/O error (a mode that refuses
    /// the read) may hold text no file does: an Everything reset refuses,
    /// naming its path, where the record is and that its permissions need
    /// fixing, sets nothing aside and wipes nothing, and its own scan
    /// refuses before it closes anything: a session open on another file and
    /// a terminal are still open. Once the record can be read, the reset
    /// loads it, writes its text and goes ahead.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_over_a_record_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt;
        let test = reset_test_state();
        let state = test.state.clone();
        state
            .workspace
            .test_workspace()
            .unwrap()
            .write_text("a.md", "hello")
            .unwrap();
        leave_dirty_record(&state, "a.md", serde_json::json!([5, [0, "Y"]])).await;
        let record = record_of(&state, "a.md");
        let open = {
            let workspace = state.workspace.test_workspace().unwrap();
            workspace.write_text("b.md", "other").unwrap();
            let mut tab = state
                .workspace
                .docs
                .attach(&workspace, "b.md", "window", None)
                .await
                .unwrap();
            let _frames = tab.take_frames();
            Arc::clone(tab.session())
        };
        let terminal = terminal(&state);
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read(&record).is_ok();
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        let kept = record.is_file();
        if kept {
            std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 file");
            return;
        }
        assert_eq!(
            (
                status,
                body["code"].clone(),
                body["paths"].clone(),
                body["unusable"].clone(),
                kept
            ),
            (
                StatusCode::CONFLICT,
                serde_json::json!("unsaved_documents"),
                serde_json::json!(["a.md"]),
                serde_json::Value::Null,
                true
            ),
            "{body}"
        );
        let sentence = body["error"].as_str().unwrap_or_default();
        assert!(
            sentence.contains(record.to_str().unwrap()) && sentence.contains("permissions"),
            "the refusal does not say where the record is or what clears it: {sentence}"
        );
        assert!(
            state
                .workspace
                .docs
                .get("b.md")
                .is_some_and(|session| Arc::ptr_eq(&session, &open)),
            "the refusal closed the session open on another file: {body}"
        );
        assert!(
            state
                .terminal_sessions
                .roster()
                .iter()
                .any(|entry| entry.id == terminal.id()),
            "the refusal closed the terminal: {body}"
        );

        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_ne!(body["code"], "unsaved_documents", "{status}: {body}");
        assert_eq!(
            std::fs::read_to_string(state.workspace.root.join("a.md")).unwrap(),
            "helloY"
        );
    }

    /// A directory of the record store the reset cannot list may hold text
    /// no session does: an Everything reset refuses while it cannot read it,
    /// naming the directory of the workspace its records are for.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_while_a_directory_of_records_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let test = reset_test_state();
        let state = test.state.clone();
        state
            .workspace
            .test_workspace()
            .unwrap()
            .write_text("sub/a.md", "hello")
            .unwrap();
        leave_dirty_record(&state, "sub/a.md", serde_json::json!([5, [0, "Y"]])).await;
        let records = record_of(&state, "sub/a.md")
            .parent()
            .unwrap()
            .to_path_buf();
        std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read_dir(&records).is_ok();
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        assert_eq!(
            (status, body["code"].clone(), body["paths"].clone()),
            (
                StatusCode::CONFLICT,
                serde_json::json!("unsaved_documents"),
                serde_json::json!(["sub/"])
            ),
            "{body}"
        );
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .contains("fix the permissions"),
            "the refusal says how to clear it: {body}"
        );
        assert!(record_of(&state, "sub/a.md").is_file());
    }

    /// What a reader cannot use, written where `path`'s record goes.
    const UNUSABLE_RECORD: &[u8] = br#"{"not": "a record"}"#;

    fn leave_unusable_record(state: &AppState, path: &str) {
        state
            .workspace
            .test_workspace()
            .unwrap()
            .editor_sessions()
            .unwrap()
            .write_atomic_stream(
                &format!("v1/documents/{path}.json"),
                chan_workspace::AtomicWriteKind::Bytes,
                |sink| sink.write_chunk(UNUSABLE_RECORD),
            )
            .unwrap();
    }

    /// A record the reader cannot use may still be text no session holds:
    /// an Everything reset refuses over it, naming its path, where the store
    /// keeps it and why it cannot be used, and saying how to clear it. Once
    /// that file is removed, the reset goes ahead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_over_a_record_it_cannot_use() {
        let test = reset_test_state();
        let state = test.state.clone();
        leave_unusable_record(&state, "x.md");
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_eq!(
            (status, body["code"].clone(), body["paths"].clone()),
            (
                StatusCode::CONFLICT,
                serde_json::json!("unsaved_documents"),
                serde_json::json!(["x.md"])
            ),
            "{body}"
        );
        let named = body["unusable"].as_array().cloned().unwrap_or_default();
        let [unusable] = named.as_slice() else {
            panic!("one unusable record named: {body}");
        };
        let place = std::path::PathBuf::from(unusable["record"].as_str().unwrap());
        assert_eq!(unusable["path"], "x.md", "{body}");
        assert!(
            unusable["reason"].as_str().unwrap().contains("parse"),
            "{body}"
        );
        assert_eq!(std::fs::read(&place).unwrap(), UNUSABLE_RECORD, "{body}");
        let sentence = body["error"].as_str().unwrap();
        assert!(
            sentence.contains(place.to_str().unwrap()) && sentence.contains("remove"),
            "{sentence}"
        );
        let view = state.workspace.read_view().unwrap();
        let warnings: Vec<_> = view
            .recovery_warnings()
            .unwrap()
            .into_iter()
            .map(|warning| (warning.kind, warning.path))
            .collect();
        assert_eq!(
            warnings,
            vec![("unusable_recovery", "x.md".to_string())],
            "a workspace warning names it"
        );

        std::fs::remove_file(&place).unwrap();
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_ne!(body["code"], "unsaved_documents", "{status}: {body}");
    }

    /// A tab open on the file of a record the reader cannot use does not let
    /// a reset wipe that record: its session never removes or overwrites a
    /// record it could not use, so the reset refuses over it as it does with
    /// no tab open, and the record is kept.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_open_tab_does_not_let_a_reset_wipe_a_record_it_cannot_use() {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("x.md", "hello").unwrap();
        leave_unusable_record(&state, "x.md");
        let mut tab = state
            .workspace
            .docs
            .attach(&workspace, "x.md", "window", None)
            .await
            .unwrap();
        let _frames = tab.take_frames();
        drop(workspace);

        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_eq!(
            (status, body["code"].clone(), body["paths"].clone()),
            (
                StatusCode::CONFLICT,
                serde_json::json!("unsaved_documents"),
                serde_json::json!(["x.md"])
            ),
            "{body}"
        );
        let kept = body["unusable"][0]["record"]
            .as_str()
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| record_of(&state, "x.md"));
        assert_eq!(
            std::fs::read(&kept).ok().as_deref(),
            Some(UNUSABLE_RECORD),
            "{body}"
        );
    }

    /// Leave an element of the drawing at `path` confirmed and recorded but
    /// not written, as a process that ended before its flush leaves it.
    async fn leave_dirty_scene_record(state: &AppState, path: &str) {
        let workspace = state.workspace.test_workspace().unwrap();
        let before = Arc::new(crate::path_gate::scene_sessions::SceneRegistry::new());
        let mut canvas = before.attach(&workspace, path, "w-before").await.unwrap();
        let _frames = canvas.take_frames();
        canvas
            .push(
                vec![serde_json::json!({
                    "id": "recovered", "type": "rectangle", "version": 1, "versionNonce": 1,
                    "index": "a1", "isDeleted": false,
                })],
                None,
                None,
            )
            .unwrap();
        before
            .flush_pass(&workspace, &crate::self_writes::SelfWrites::new())
            .await;
        assert!(
            workspace
                .paths()
                .editor_sessions
                .join(format!("v1/scenes/{path}.json"))
                .is_file(),
            "the record was left"
        );
    }

    /// An Everything reset's own load makes no draft it would then wipe: a
    /// dirty record whose file is gone (deleted, or a directory on its path
    /// a file now), of a document or a drawing, refuses the reset, naming its
    /// path. The refusal's reopen keeps the text as a draft and says so, as
    /// every open does, and a later reset wipes that draft knowingly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_over_a_record_whose_file_is_gone() {
        let board = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        for (path, drawing, parent_is_a_file) in [
            ("d/a.md", false, false),
            ("d/a.md", false, true),
            ("d/b.excalidraw", true, false),
            ("d/b.excalidraw", true, true),
        ] {
            let case = format!("{path}, parent a file: {parent_is_a_file}");
            let test = reset_test_state();
            let state = test.state.clone();
            let root = state.workspace.root.clone();
            if drawing {
                state
                    .workspace
                    .test_workspace()
                    .unwrap()
                    .write_text(path, board)
                    .unwrap();
                leave_dirty_scene_record(&state, path).await;
            } else {
                state
                    .workspace
                    .test_workspace()
                    .unwrap()
                    .write_text(path, "hello")
                    .unwrap();
                leave_dirty_record(&state, path, serde_json::json!([5, [0, "Y"]])).await;
            }
            if parent_is_a_file {
                std::fs::remove_dir_all(root.join("d")).unwrap();
                std::fs::write(root.join("d"), "a file now").unwrap();
            } else {
                std::fs::remove_file(root.join(path)).unwrap();
            }

            let (status, body) = reset(&state, ResetModeView::Everything).await;
            assert_eq!(
                (status, body["code"].clone(), body["paths"].clone()),
                (
                    StatusCode::CONFLICT,
                    serde_json::json!("unsaved_documents"),
                    serde_json::json!([path])
                ),
                "{case}: {body}"
            );
            let notices = if drawing {
                state.workspace.scenes.recovery_notices()
            } else {
                state.workspace.docs.recovery_notices()
            };
            let [crate::path_gate::collab_sessions::RecoveryNotice::Draft { draft, .. }] =
                notices.as_slice()
            else {
                panic!("{case}: one draft notice after the refusal: {notices:?}");
            };
            // The refusal says where the text is now: the draft its reopen
            // made.
            assert_eq!(
                body["drafts"],
                serde_json::json!([{"path": path, "draft": draft}]),
                "{case}: {body}"
            );
            assert!(
                body["error"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(draft.as_str()),
                "{case}: {body}"
            );
            let primary = if drawing {
                format!("{draft}.excalidraw")
            } else {
                "draft.md".to_string()
            };
            let kept = std::fs::read_to_string(
                state
                    .workspace
                    .test_workspace()
                    .unwrap()
                    .drafts_dir()
                    .join(draft)
                    .join(primary),
            )
            .unwrap();
            assert!(
                kept.contains(if drawing { "recovered" } else { "helloY" }),
                "{case}: {kept}"
            );

            // The draft holds text that exists nowhere else: a later reset
            // refuses over it, naming it, until it is saved or discarded.
            let (status, body) = reset(&state, ResetModeView::Everything).await;
            assert_eq!(
                (status, body["code"].clone(), body["drafts"].clone()),
                (
                    StatusCode::CONFLICT,
                    serde_json::json!("unsaved_documents"),
                    serde_json::json!([{"draft": draft}])
                ),
                "{case}: {body}"
            );
            state
                .workspace
                .test_workspace()
                .unwrap()
                .discard_draft(draft)
                .unwrap();
            let (status, body) = reset(&state, ResetModeView::Everything).await;
            assert_ne!(
                body["code"], "unsaved_documents",
                "{case}: {status}: {body}"
            );
        }
    }

    /// A listing of the record store that skipped an entry it could not read
    /// (an entry error, injected here) may have missed a record: an
    /// Everything reset refuses, naming the directory of the workspace its
    /// records are for, and wipes nothing. Once the listing reads every
    /// entry, the reset loads the record, writes its text and goes ahead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_while_a_listing_of_records_skips_an_entry() {
        let test = reset_test_state();
        let state = test.state.clone();
        state
            .workspace
            .test_workspace()
            .unwrap()
            .write_text("sub/a.md", "hello")
            .unwrap();
        leave_dirty_record(&state, "sub/a.md", serde_json::json!([5, [0, "Y"]])).await;
        let record = record_of(&state, "sub/a.md");
        let fault = chan_workspace::list_entry_faults::fail_entries_of(record.parent().unwrap());
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_eq!(
            (
                status,
                body["code"].clone(),
                body["paths"].clone(),
                record.is_file()
            ),
            (
                StatusCode::CONFLICT,
                serde_json::json!("unsaved_documents"),
                serde_json::json!(["sub/"]),
                true
            ),
            "{body}"
        );

        drop(fault);
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_ne!(body["code"], "unsaved_documents", "{status}: {body}");
        assert_eq!(
            std::fs::read_to_string(state.workspace.root.join("sub/a.md")).unwrap(),
            "helloY"
        );
    }

    /// An Everything reset that wiped the records and drafts forgets the
    /// notices that name them, although its workspace, no longer registered
    /// after such a reset, is not reopened.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_forgets_the_recovery_notices() {
        use crate::path_gate::collab_sessions::RecoveryNotice;
        let test = reset_test_state();
        let state = test.state.clone();
        state
            .workspace
            .docs
            .test_note_recovery(RecoveryNotice::Conflict {
                path: "a.md".into(),
            });
        state
            .workspace
            .scenes
            .test_note_recovery(RecoveryNotice::Conflict {
                path: "b.excalidraw".into(),
            });
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_ne!(body["code"], "unsaved_documents", "{status}: {body}");
        assert_eq!(
            (
                state.workspace.docs.recovery_notices(),
                state.workspace.scenes.recovery_notices()
            ),
            (Vec::new(), Vec::new()),
            "the reset answered {status}: {body}"
        );
    }

    /// An open document socket does not hold the workspace past its attach,
    /// so a reset drains and runs while a live tab is open.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_live_document_socket_does_not_hold_a_reset_at_its_drain() {
        use futures::StreamExt;
        let test = reset_test_state();
        let state = test.state.clone();
        state
            .workspace
            .test_workspace()
            .unwrap()
            .write_text("live.md", "one")
            .unwrap();
        let app = axum::Router::new()
            .route(
                "/api/doc/ws",
                axum::routing::get(crate::path_gate::session::doc::api_doc_ws),
            )
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (mut client, _) = tokio_tungstenite::connect_async(format!(
            "ws://{address}/api/doc/ws?path=live.md&w=win-1"
        ))
        .await
        .unwrap();
        let mut frames = Vec::new();
        while frames.len() < 2 {
            let message = tokio::time::timeout(Duration::from_secs(10), client.next())
                .await
                .expect("the attach is answered")
                .unwrap()
                .unwrap();
            if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                frames.push(text.to_string());
            }
        }
        assert!(frames[1].contains("\"snapshot\""), "{frames:?}");

        let (status, body) = reset(&state, ResetModeView::Workspace).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        server.abort();
    }

    /// An open drawing socket does not hold the workspace past its attach
    /// either.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_live_drawing_socket_does_not_hold_a_reset_at_its_drain() {
        use futures::StreamExt;
        let test = reset_test_state();
        let state = test.state.clone();
        state
            .workspace.test_workspace()
            .unwrap()
            .write_text(
                "live.excalidraw",
                r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
            )
            .unwrap();
        let app = axum::Router::new()
            .route(
                "/api/scene/ws",
                axum::routing::get(crate::path_gate::session::scene::api_scene_ws),
            )
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (mut client, _) = tokio_tungstenite::connect_async(format!(
            "ws://{address}/api/scene/ws?path=live.excalidraw&w=win-1"
        ))
        .await
        .unwrap();
        let mut frames = Vec::new();
        while frames.len() < 2 {
            let message = tokio::time::timeout(Duration::from_secs(10), client.next())
                .await
                .expect("the attach is answered")
                .unwrap()
                .unwrap();
            if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                frames.push(text.to_string());
            }
        }
        assert!(frames[1].contains("\"snapshot\""), "{frames:?}");

        let (status, body) = reset(&state, ResetModeView::Workspace).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        server.abort();
    }

    /// A page's socket, as a test dials it.
    type Socket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// Serve `app` on a loopback port and dial `target` there: the socket
    /// past its `hello`, the frame after it, which answers the attach, and
    /// the server.
    async fn dial_served(
        app: axum::Router,
        target: &str,
    ) -> (Socket, serde_json::Value, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{address}{target}"))
            .await
            .unwrap();
        let (texts, close) = heard_until(&mut client, 2, Duration::from_secs(10)).await;
        assert_eq!(
            (texts.len(), close, &texts[0]["type"]),
            (2, None, &serde_json::json!("hello")),
            "the hello and the attach's answer: {texts:?}"
        );
        (client, texts[1].clone(), server)
    }

    /// The text frames `client` hears until it has heard `count` of them,
    /// its close comes, its transport ends or nothing comes for `quiet`,
    /// whichever is first, and the close's code and reason where one came.
    async fn heard_until(
        client: &mut Socket,
        count: usize,
        quiet: Duration,
    ) -> (Vec<serde_json::Value>, Option<(u16, String)>) {
        use futures::StreamExt;
        use tokio_tungstenite::tungstenite::Message as Sent;
        let mut texts = Vec::new();
        while texts.len() < count {
            let Ok(message) = tokio::time::timeout(quiet, client.next()).await else {
                break;
            };
            match message {
                Some(Ok(Sent::Text(text))) => texts.push(serde_json::from_str(&text).unwrap()),
                Some(Ok(Sent::Close(frame))) => {
                    let close = frame.map(|f| (u16::from(f.code), f.reason.to_string()));
                    return (texts, close);
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => break,
            }
        }
        (texts, None)
    }

    /// The bytes of the files the editor-session store holds for the
    /// document or drawing `name` under `dir` (`documents` or `scenes`): its
    /// record and a document's journal, each as it is, or none.
    fn stored_for(state: &AppState, dir: &str, name: &str) -> Vec<Option<Vec<u8>>> {
        let store = state
            .workspace
            .test_workspace()
            .unwrap()
            .paths()
            .editor_sessions
            .join("v1")
            .join(dir);
        [format!("{name}.json"), format!("{name}.journal")]
            .iter()
            .map(|file| std::fs::read(store.join(file)).ok())
            .collect()
    }

    /// The answer of a reset whose drain runs out its bound beside the
    /// reference the test keeps, and whether it put the same workspace back
    /// with the gate open in the generation after `generation`.
    async fn busy_restore(
        state: &Arc<AppState>,
        kept: &Arc<Workspace>,
        generation: u64,
    ) -> (StatusCode, serde_json::Value, bool) {
        let (status, body) = reset(state, ResetModeView::Workspace).await;
        let restored = state
            .workspace
            .test_workspace()
            .is_ok_and(|current| Arc::ptr_eq(&current, kept))
            && state.workspace.gate.test_open()
            && state.workspace.gate.test_generation() == generation + 1;
        (status, body, restored)
    }

    /// A document socket attached in one generation, whose workspace a reset
    /// then cannot drain (the test keeps a reference to it) and puts back in
    /// the next, refuses its next push: the reset answers 409 with the
    /// workspace it began with in the cell and the gate open in the next
    /// generation, and the push hears the `resetting` error frame and a 1008
    /// close naming it, with no `push-ok`. The push is refused at its
    /// acceptance, before its receipt or its record step, since its
    /// attachment is of the generation the reset left: the session's text,
    /// its record and journal, and the file are as they were.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_document_socket_attached_before_a_busy_restore_refuses_its_next_push() {
        use futures::SinkExt;
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let generation = state.workspace.gate.test_generation();
        let app = axum::Router::new()
            .route(
                "/api/doc/ws",
                axum::routing::get(crate::path_gate::session::doc::api_doc_ws),
            )
            .with_state(state.clone());
        let (mut client, snapshot, server) =
            dial_served(app, "/api/doc/ws?path=live.md&w=win-1").await;
        assert_eq!(snapshot["type"], "snapshot", "{snapshot}");

        let (status, body, restored) = busy_restore(&state, &workspace, generation).await;
        assert_eq!(
            (status, restored),
            (StatusCode::CONFLICT, true),
            "(the reset's answer, the same workspace back in the next generation): {body}"
        );
        let stored = stored_for(&state, "documents", "live.md");
        let push = serde_json::json!({
            "type": "push", "version": snapshot["version"], "epoch": snapshot["epoch"],
            "updates": [{"clientID": "c1", "changes": [3, [0, "Y"]]}],
        });
        client
            .send(tokio_tungstenite::tungstenite::Message::text(
                push.to_string(),
            ))
            .await
            .unwrap();
        let (heard, close) = heard_until(&mut client, usize::MAX, Duration::from_secs(5)).await;
        let refused = heard
            .last()
            .is_some_and(|frame| frame["type"] == "error" && frame["reason"] == "resetting");
        let accepted = heard.iter().any(|frame| frame["type"] == "push-ok");
        let text = state
            .workspace
            .docs
            .get("live.md")
            .map(|session| session.http_read_view().content);
        assert_eq!(
            (
                refused,
                accepted,
                close,
                text.as_deref(),
                stored_for(&state, "documents", "live.md") == stored,
                std::fs::read_to_string(state.workspace.root.join("live.md")).unwrap()
            ),
            (
                true,
                false,
                Some((1008, "resetting".to_string())),
                Some("one"),
                true,
                "one".to_string()
            ),
            "(the push heard resetting last, a push-ok, the close, the session's text, the \
             store as it was, the file) after {heard:?}"
        );
        drop(workspace);
        server.abort();
    }

    /// A drawing socket attached in one generation refuses its next push
    /// once a reset that cannot drain its workspace puts it back in the
    /// next, as a document socket does: the `resetting` error frame and a
    /// 1008 close naming it, with no `push-ok`. The push is refused under
    /// the session's state lock before it changes anything: the scene, its
    /// version, the store and the file are as they were.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drawing_socket_attached_before_a_busy_restore_refuses_its_next_push() {
        use futures::SinkExt;
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        let board = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        workspace.write_text("live.excalidraw", board).unwrap();
        let generation = state.workspace.gate.test_generation();
        let app = axum::Router::new()
            .route(
                "/api/scene/ws",
                axum::routing::get(crate::path_gate::session::scene::api_scene_ws),
            )
            .with_state(state.clone());
        let (mut client, snapshot, server) =
            dial_served(app, "/api/scene/ws?path=live.excalidraw&w=win-1").await;
        assert_eq!(snapshot["type"], "snapshot", "{snapshot}");
        let view = |state: &Arc<AppState>| {
            state
                .workspace
                .scenes
                .get("live.excalidraw")
                .map(|session| {
                    let view = session.http_read_view();
                    (view.content, view.authority_version)
                })
        };

        let (status, body, restored) = busy_restore(&state, &workspace, generation).await;
        assert_eq!(
            (status, restored),
            (StatusCode::CONFLICT, true),
            "(the reset's answer, the same workspace back in the next generation): {body}"
        );
        let (held, stored) = (
            view(&state),
            stored_for(&state, "scenes", "live.excalidraw"),
        );
        let push = serde_json::json!({
            "type": "push",
            "elements": [{
                "id": "x", "type": "rectangle", "version": 1, "versionNonce": 1,
                "index": "a1", "isDeleted": false,
            }],
        });
        client
            .send(tokio_tungstenite::tungstenite::Message::text(
                push.to_string(),
            ))
            .await
            .unwrap();
        let (heard, close) = heard_until(&mut client, usize::MAX, Duration::from_secs(5)).await;
        let refused = heard
            .last()
            .is_some_and(|frame| frame["type"] == "error" && frame["reason"] == "resetting");
        let accepted = heard.iter().any(|frame| frame["type"] == "push-ok");
        assert_eq!(
            (
                refused,
                accepted,
                close,
                view(&state) == held && held.is_some(),
                stored_for(&state, "scenes", "live.excalidraw") == stored,
                std::fs::read_to_string(state.workspace.root.join("live.excalidraw")).unwrap()
            ),
            (
                true,
                false,
                Some((1008, "resetting".to_string())),
                true,
                true,
                board.to_string()
            ),
            "(the push heard resetting last, a push-ok, the close, the scene and its version \
             as they were, the store as it was, the file) after {heard:?}"
        );
        drop(workspace);
        server.abort();
    }

    /// A resumed sync held right after its attach, made in one generation,
    /// while a reset restores the workspace it could not drain in the next:
    /// the held exchange keeps the workspace it attached in until its flush,
    /// and the drain, shortened for this, runs out, so the restore ends well
    /// inside the push's record budget and the sync's answer limit. Let go,
    /// the push is refused, since the attachment is of the generation the
    /// reset left, and the answer is 200 whose last frame is the `resetting`
    /// error frame. The session's text, its record and journal, and the file
    /// are as they were.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sync_held_after_its_attach_across_a_busy_restore_ends_with_resetting() {
        use crate::path_gate::session::doc::tests::post_sync;
        use sha2::Digest;
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let lock_dir = workspace.paths().lock.clone();
        drop(workspace);
        let (status, opened) = post_sync(
            &state,
            serde_json::json!({"path": "live.md", "w": "win-1", "client": "c0"}),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "fixture: the opening sync: {opened}"
        );
        let epoch = opened["frames"][1]["epoch"].clone();
        assert!(
            epoch.is_string(),
            "fixture: the snapshot names its object: {opened}"
        );
        super::super::metadata::set_test_wait_bounds(
            &lock_dir,
            super::super::metadata::TestWaitBounds {
                drain: Some(Duration::from_millis(100)),
                ..Default::default()
            },
        );
        let (attached, release) =
            crate::path_gate::session::doc::test_wait_after_next_sync_attach(&state.workspace.root);
        let body = serde_json::json!({
            "path": "live.md", "w": "win-1", "client": "c1",
            "epoch": epoch, "version": 0,
            "base_sha256": format!("{:x}", sha2::Sha256::digest(b"one")),
            "push": {
                "type": "push", "version": 0, "epoch": epoch,
                "updates": [{"clientID": "c1", "seq": 1, "changes": [3, [0, "Y"]]}],
            },
        });
        let answering = tokio::spawn({
            let state = state.clone();
            async move { post_sync(&state, body).await }
        });
        tokio::time::timeout(Duration::from_secs(5), attached)
            .await
            .expect("the sync attaches within the window")
            .expect("the hold says so");
        let generation = state.workspace.gate.test_generation();
        let (reset_status, reset_body) = reset(&state, ResetModeView::Workspace).await;
        let restored = (
            state.workspace.gate.test_open(),
            state.workspace.gate.test_generation(),
        );
        let stored = stored_for(&state, "documents", "live.md");
        let _ = release.send(());
        let (status, answer) = tokio::time::timeout(Duration::from_secs(10), answering)
            .await
            .expect("the sync answers")
            .unwrap();
        let last = answer["frames"]
            .as_array()
            .and_then(|frames| frames.last())
            .cloned()
            .unwrap_or_default();
        let text = state
            .workspace
            .docs
            .get("live.md")
            .map(|session| session.http_read_view().content);
        assert_eq!(
            (
                reset_status,
                restored,
                status,
                (&last["type"], &last["reason"]),
                text.as_deref(),
                stored_for(&state, "documents", "live.md") == stored,
                std::fs::read_to_string(state.workspace.root.join("live.md")).unwrap()
            ),
            (
                StatusCode::CONFLICT,
                (true, generation + 1),
                StatusCode::OK,
                (&serde_json::json!("error"), &serde_json::json!("resetting")),
                Some("one"),
                true,
                "one".to_string()
            ),
            "(the reset's answer, the gate (open, generation) after it, the sync's answer, \
             its last frame, the session's text, the store as it was, the file); the reset \
             said {reset_body}, the sync {answer}"
        );
    }

    /// A removal's hold on the editors, taken as a removal takes it, which
    /// keeps them frozen until it drops.
    async fn removal_hold(state: &Arc<AppState>) -> Box<dyn std::any::Any + Send> {
        Box::new(
            crate::path_gate::lifecycle::metadata::hold_editors(Arc::clone(state))
                .await
                .expect("a hold on the editors")
                .0,
        )
    }

    /// The editors' freeze is held by each holder, not set by the last one:
    /// one holder's end lets go of its own hold only, and every push is
    /// refused while any holder holds. Two removals' holds; a removal's hold
    /// that ends while a reset's or an import's freeze holds; and that
    /// freeze ending while a removal's hold holds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_holders_end_thaws_none_of_the_others() {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let mut doc = state
            .workspace
            .docs
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let _frames = doc.take_frames();
        drop(workspace);
        let push = async |doc: &crate::path_gate::doc_sessions::DocAttachHandle| {
            let view = doc.session().http_read_view();
            let end = view.content.encode_utf16().count();
            doc.push(
                match state.workspace.test_workspace() {
                    Ok(ref workspace) => Ok(workspace),
                    Err(e) => Err(e),
                },
                view.authority_version,
                None,
                vec![crate::path_gate::doc_sessions::changes::UpdateJson {
                    client_id: "c1".into(),
                    changes: serde_json::from_value(serde_json::json!([end, [0, "!"]])).unwrap(),
                }],
            )
            .await
        };
        let refused = |pushed: Result<u64, crate::path_gate::doc_sessions::PushError>,
                       when: &str| {
            assert!(
                matches!(
                    pushed,
                    Err(crate::path_gate::doc_sessions::PushError::Resetting)
                ),
                "a push {when} answered {pushed:?}"
            )
        };

        let first = removal_hold(&state).await;
        let second = removal_hold(&state).await;
        drop(first);
        refused(push(&doc).await, "after one of two removals' holds ended");
        drop(second);
        assert!(
            push(&doc).await.is_ok(),
            "a push with no holder left was refused"
        );

        let hold = removal_hold(&state).await;
        let reset = EditorFreeze::new(&state);
        drop(hold);
        refused(
            push(&doc).await,
            "after a removal's hold ended inside a reset",
        );
        drop(reset);
        assert!(
            push(&doc).await.is_ok(),
            "a push with no holder left was refused"
        );

        let reset = EditorFreeze::new(&state);
        let hold = removal_hold(&state).await;
        drop(reset);
        refused(
            push(&doc).await,
            "after a reset ended inside a removal's hold",
        );
        drop(hold);
        assert!(
            push(&doc).await.is_ok(),
            "a push with no holder left was refused"
        );
    }

    /// An Everything reset wipes the drafts, which hold text that exists
    /// nowhere else, so it refuses as a forget does while a draft holds text:
    /// before it closes anything, naming the draft, the session, the terminal
    /// and the draft as they were.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_over_a_draft_that_holds_text_and_closes_nothing() {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let mut doc = state
            .workspace
            .docs
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let mut frames = doc.take_frames();
        workspace
            .create_draft("untitled-1", "draft.md", "typed and kept nowhere else")
            .unwrap();
        let drafts = workspace.paths().drafts.clone();
        let terminal = terminal(&state);
        drop(workspace);

        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "unsaved_documents", "{body}");
        assert!(
            body["drafts"]
                .as_array()
                .is_some_and(|drafts| drafts.iter().any(|held| held["draft"] == "untitled-1")),
            "the refusal did not name the draft: {body}"
        );
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|said| said.contains("untitled-1")),
            "{body}"
        );
        assert!(drafts.join("untitled-1/draft.md").is_file());
        assert!(state.workspace.docs.get("live.md").is_some());
        assert!(state
            .terminal_sessions
            .roster()
            .iter()
            .any(|entry| entry.id == terminal.id()));
        assert!(
            state.workspace.test_workspace().is_ok(),
            "the cell is restored"
        );
        assert!(!std::iter::from_fn(|| frames.try_recv().ok()).any(|frame| {
            serde_json::from_str::<serde_json::Value>(&frame).unwrap()["type"] == "closed"
        }));
    }

    /// A draft that holds no text, a directory with nothing but its lifetime
    /// marker and empty files, refuses no reset: an Everything reset goes
    /// ahead over it and wipes it. (The reset drops the workspace's row, so
    /// this fixture's reopen then answers that it is not registered.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_goes_ahead_over_a_draft_that_holds_no_text() {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace
            .create_draft("untitled-1", "draft.md", "")
            .unwrap();
        workspace.create_draft_dir("untitled-2").unwrap();
        let drafts = workspace.paths().drafts.clone();
        drop(workspace);
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_ne!(body["code"], "unsaved_documents", "{status}: {body}");
        assert!(
            !drafts.exists(),
            "the reset kept the drafts: {status}: {body}"
        );
    }

    /// A reset's close records every drawing before it writes any
    /// document's file, as a removal's hold does: looked at the reset's
    /// first write of the document's file, with its record write of the
    /// drawing held a while first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_reset_records_every_drawing_before_it_writes_a_document() {
        let test = reset_test_state();
        let state = test.state.clone();
        let (doc, canvas) = dirty_note_and_board(&state).await;
        let frozen =
            || state.workspace.docs.freezes().held() || state.workspace.scenes.freezes().held();
        let (out_of_order, (status, body)) =
            crate::path_gate::doc_sessions::wrote_a_document_before_a_drawings_record(
                doc.session(),
                canvas.session(),
                frozen,
                || {
                    let state = state.clone();
                    tokio::spawn(async move { reset(&state, ResetModeView::Workspace).await })
                },
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            !out_of_order,
            "the reset wrote the document's file before the drawing's record"
        );
    }

    /// A note and a board in sessions of `state`'s tenant, each holding a
    /// change no write has kept, with their attachments.
    async fn dirty_note_and_board(
        state: &Arc<AppState>,
    ) -> (
        crate::path_gate::doc_sessions::DocAttachHandle,
        crate::path_gate::scene_sessions::SceneAttachHandle,
    ) {
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let board = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        workspace.write_text("live.excalidraw", board).unwrap();
        let mut doc = state
            .workspace
            .docs
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let _ = doc.take_frames();
        let mut canvas = state
            .workspace
            .scenes
            .attach(&workspace, "live.excalidraw", "window")
            .await
            .unwrap();
        let _ = canvas.take_frames();
        doc.push(
            Ok(&workspace),
            0,
            None,
            vec![crate::path_gate::doc_sessions::changes::UpdateJson {
                client_id: "c1".into(),
                changes: serde_json::from_value(serde_json::json!([3, [0, "Y"]])).unwrap(),
            }],
        )
        .await
        .unwrap();
        canvas
            .push(
                vec![serde_json::json!({
                    "id": "x", "type": "rectangle", "version": 1, "versionNonce": 1,
                    "index": "a1", "isDeleted": false,
                })],
                None,
                None,
            )
            .unwrap();
        (doc, canvas)
    }

    /// A route that fills the cell again beside a stop, as a reset or an
    /// import whose first wait ended busy does, closes the sessions itself
    /// as the stopped flushers would, and records every drawing before it
    /// writes any document's file there too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_refill_at_a_stop_records_every_drawing_before_it_writes_a_document() {
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let test = reset_test_state_stopped_by(Some(stopped));
        let state = test.state.clone();
        let (doc, canvas) = dirty_note_and_board(&state).await;
        stop.send(true).expect("the tenant's state listens");
        let frozen =
            || state.workspace.docs.freezes().held() || state.workspace.scenes.freezes().held();
        let (out_of_order, ()) =
            crate::path_gate::doc_sessions::wrote_a_document_before_a_drawings_record(
                doc.session(),
                canvas.session(),
                frozen,
                || {
                    let state = state.clone();
                    tokio::spawn(crate::path_gate::top_level(async move {
                        let mut cell = Arc::clone(&state.workspace.cell).write_owned().await;
                        let workspace = cell.take().expect("a filled cell").workspace;
                        let aggression = workspace_search_aggression(&state).unwrap();
                        let owner = state.workspace.gate.test_generation();
                        install_workspace_cell(&state, &mut cell, workspace, aggression, owner)
                            .await
                            .expect("the fill is in the gate's generation");
                    }))
                },
            )
            .await;
        assert!(
            !out_of_order,
            "the refill at a stop wrote the document's file before the drawing's record"
        );
        assert_eq!(
            std::fs::read_to_string(state.workspace.root.join("live.md")).unwrap(),
            "oneY"
        );
    }

    /// A reset whose close of a session is not admitted to its path in time,
    /// a holder keeping the path past every deadline, leaves that session
    /// open with its unwritten text and its record as they were, restores
    /// the cell, opens the path gate again and answers busy. Once the path
    /// is free the same reset completes, writing the session's text.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_whose_close_meets_a_busy_path_keeps_the_session_and_answers_busy() {
        check_a_close_that_meets_a_busy_path(false).await;
    }

    /// An import whose close of a session is not admitted to its path in
    /// time keeps the session and answers busy over the restored cell and an
    /// open gate, as a reset's does, and completes once the path is free.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_whose_close_meets_a_busy_path_keeps_the_session_and_answers_busy() {
        check_a_close_that_meets_a_busy_path(true).await;
    }

    async fn check_a_close_that_meets_a_busy_path(import: bool) {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let archive_dir = tempfile::tempdir().unwrap();
        let archive = import.then(|| {
            let path = archive_dir.path().join("metadata.tar.zst");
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
            std::fs::read(path).unwrap()
        });
        let doc = state
            .workspace
            .docs
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        doc.session().apply_replace("c1", "oneY").unwrap();
        doc.session().persist_recovery(&workspace).await;
        let record = workspace
            .paths()
            .editor_sessions
            .join("v1/documents/live.md.json");
        let recorded = std::fs::read(&record).expect("fixture: the text is recorded");
        drop(workspace);

        let held = state.workspace.gate.test_hold_key("live.md").await;
        let busy = session_operation(state.clone(), archive.as_deref()).await;
        assert_eq!(busy.status(), StatusCode::CONFLICT, "import {import}: busy");
        assert!(
            state
                .workspace
                .docs
                .get("live.md")
                .is_some_and(|live| Arc::ptr_eq(&live, doc.session())),
            "import {import}: the session stays open"
        );
        assert_eq!(doc.session().http_read_view().content, "oneY");
        assert_eq!(
            std::fs::read(&record).unwrap(),
            recorded,
            "import {import}: its record"
        );
        assert_eq!(
            std::fs::read_to_string(state.workspace.root.join("live.md")).unwrap(),
            "one"
        );
        assert!(
            state.workspace.test_workspace().is_ok(),
            "import {import}: the cell is restored"
        );
        assert!(
            state.workspace.gate.test_open(),
            "import {import}: the gate is open again"
        );
        assert!(crate::path_gate::top_level(state.workspace.gate.admit(
            crate::path_gate::Op::Read,
            state.workspace.gate.test_generation(),
            vec!["other.md".to_owned()],
            None,
        ))
        .await
        .is_ok());

        drop(held);
        // The restored cell's fresh indexer may hold the workspace for a
        // moment: the same request meanwhile answers busy, as the handler's
        // own test of a restored cell retries.
        let mut answer = session_operation(state.clone(), archive.as_deref()).await;
        for _ in 0..10 {
            if answer.status() == StatusCode::OK {
                break;
            }
            assert_eq!(answer.status(), StatusCode::CONFLICT, "import {import}");
            tokio::time::sleep(Duration::from_millis(50)).await;
            answer = session_operation(state.clone(), archive.as_deref()).await;
        }
        assert_eq!(answer.status(), StatusCode::OK, "import {import}");
        assert!(state.workspace.docs.get("live.md").is_none());
        assert_eq!(
            std::fs::read_to_string(state.workspace.root.join("live.md")).unwrap(),
            "oneY"
        );
    }

    /// The root fence that fills the cell again and opens the path gate,
    /// meeting a lifecycle lease that holds the tree past one admission's
    /// deadline, tries again rather than leave the gate closed: the fill
    /// waits, the cell held, until the lease lets go, then ends with the
    /// cell filled and the gate open.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refill_whose_root_fence_meets_a_held_tree_tries_again_until_it_is_had() {
        use crate::path_gate::{top_level, Op, ADMISSION_WAIT};
        let test = reset_test_state();
        let state = test.state.clone();
        // A swap's first fence closed the gate; a lifecycle close holds a
        // path through it.
        let fence = top_level(state.workspace.gate.fence(None, None))
            .await
            .expect("a free tree");
        fence.close();
        drop(fence);
        let lease = top_level(state.workspace.gate.admit(
            Op::Close,
            state.workspace.gate.test_generation(),
            vec!["a.md".to_owned()],
            None,
        ))
        .await
        .expect("lifecycle work is admitted through a closed gate");
        let attempts = state.workspace.gate.test_attempts();
        let filling = tokio::spawn(top_level({
            let state = state.clone();
            async move {
                let mut cell = Arc::clone(&state.workspace.cell).write_owned().await;
                let workspace = cell.take().expect("a filled cell").workspace;
                let aggression = workspace_search_aggression(&state).unwrap();
                let owner = state.workspace.gate.test_generation();
                install_workspace_cell(&state, &mut cell, workspace, aggression, owner)
                    .await
                    .expect("the fill is in the gate's generation");
            }
        }));
        // The fence's first try, then past its first deadline.
        tokio::time::timeout(Duration::from_secs(10), async {
            while state.workspace.gate.test_attempts() == attempts {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the fill reaches its root fence");
        tokio::time::sleep(ADMISSION_WAIT * 2).await;
        assert!(
            !filling.is_finished(),
            "the fill waits for its root fence past one deadline"
        );
        assert!(
            !state.workspace.gate.test_open(),
            "the gate stays closed meanwhile"
        );
        assert!(
            matches!(
                state.workspace.test_workspace(),
                Err(crate::state::StateAccessError::Busy)
            ),
            "the cell stays held meanwhile"
        );

        drop(lease);
        tokio::time::timeout(Duration::from_secs(10), filling)
            .await
            .expect("the fill ends once the tree is free")
            .unwrap();
        assert!(
            state.workspace.test_workspace().is_ok(),
            "the cell is filled"
        );
        assert!(state.workspace.gate.test_open(), "the gate is open");
    }

    /// While a reset or an import holds its workspace out of the cell, its
    /// first root fence has closed the path gate to ordinary work and begun
    /// a new generation: a request finds the cell held and answers before it
    /// reaches the gate (the cell's own busy answer), and an admission made
    /// meanwhile, as a request that took its workspace before the swap makes
    /// it, is refused busy at once. Once the swap ends, the gate is open and
    /// every admission is in the new generation.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_and_an_import_fence_a_generation_of_the_path_gate() {
        for import in [false, true] {
            let test = reset_test_state();
            let state = test.state.clone();
            let archive_dir = tempfile::tempdir().unwrap();
            let archive = import.then(|| {
                let path = archive_dir.path().join("metadata.tar.zst");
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
                std::fs::read(path).unwrap()
            });
            let generation = state.workspace.gate.test_generation();
            let (entered, at_close) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            install_test_session_close_gate(&state.workspace.root, entered, released);
            let swapping = tokio::spawn({
                let state = state.clone();
                async move { session_operation(state, archive.as_deref()).await }
            });
            at_close.await.unwrap();
            assert_eq!(
                (
                    state.workspace.gate.test_open(),
                    state.workspace.gate.test_generation()
                ),
                (false, generation + 1),
                "import {import}: the gate is closed into a new generation"
            );
            assert!(
                matches!(
                    state.workspace.test_workspace(),
                    Err(crate::state::StateAccessError::Busy)
                ),
                "import {import}: a request meets the held cell"
            );
            let start = std::time::Instant::now();
            let refused = crate::path_gate::top_level(state.workspace.gate.admit(
                crate::path_gate::Op::Write,
                state.workspace.gate.test_generation(),
                vec!["a.md".to_owned()],
                None,
            ))
            .await;
            assert!(
                matches!(refused, Err(crate::path_gate::Busy)),
                "import {import}: an ordinary admission is refused"
            );
            assert!(start.elapsed() < Duration::from_millis(500), "at once");

            release.send(()).unwrap();
            let response = swapping.await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "import {import}");
            assert!(
                state.workspace.gate.test_open(),
                "import {import}: open again"
            );
            let lease = crate::path_gate::top_level(state.workspace.gate.admit(
                crate::path_gate::Op::Read,
                state.workspace.gate.test_generation(),
                vec!["a.md".to_owned()],
                None,
            ))
            .await
            .expect("admitted once the swap ends");
            assert_eq!(
                lease.generation(),
                generation + 1,
                "import {import}: in the new generation"
            );
        }
    }

    /// How long a test below waits for a step it expects to come. A green
    /// run reaches each long before this.
    const STEP_GUARD: Duration = Duration::from_secs(30);

    /// The tenant's admission log.
    fn admissions(state: &AppState) -> Vec<crate::path_gate::witness::AdmissionRecord> {
        state.workspace.gate.test_witness().admissions()
    }

    /// A workspace-mode reset of `state`, or with `archive` an import of it,
    /// on an admit the row's own mint made in the generation the gate is in
    /// now: the answer its operation gives.
    async fn swap_on_its_own_admit(state: &Arc<AppState>, archive: Option<&[u8]>) -> Response {
        use crate::path_gate::endpoint::{PostMetadataImport, PostStorageReset};
        use crate::path_gate::http::test_support::minted_admit;
        match archive {
            Some(archive) => {
                let input =
                    super::super::metadata::ImportArchive::new(archive.to_vec(), false, false)
                        .expect("an exported archive holds bytes");
                let admit =
                    minted_admit::<PostMetadataImport>(state, "/api/metadata/import", input).await;
                crate::path_gate::top_level(state.workspace.op_metadata_import(state, admit)).await
            }
            None => {
                let input = ResetBody {
                    mode: ResetModeView::Workspace,
                };
                let admit =
                    minted_admit::<PostStorageReset>(state, "/api/storage/reset", input).await;
                crate::path_gate::top_level(state.workspace.op_storage_reset(state, admit)).await
            }
        }
    }

    /// An archive of `state`'s own metadata, as an import's body carries it.
    fn own_metadata_archive(state: &AppState) -> Vec<u8> {
        let exported = tempfile::tempdir().unwrap();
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
        std::fs::read(path).unwrap()
    }

    /// A reset minted in the generation the gate is in, which passed its
    /// cell check and then waited while another reset ran its whole swap,
    /// finds the gate one generation on at its first root fence: it answers
    /// busy with `Retry-After` and changes nothing, and the cell holds the
    /// workspace the other reset put there.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_that_waited_behind_another_swap_is_refused_at_its_first_fence() {
        check_a_swap_that_waited_behind_another(false).await;
    }

    /// An import that waited behind another swap is refused at its first
    /// root fence as a reset is, with the import's busy words and, for this
    /// refusal alone, `Retry-After`; nothing is imported.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_that_waited_behind_another_swap_answers_409_with_retry_after() {
        check_a_swap_that_waited_behind_another(true).await;
    }

    /// The waiting swap, a reset or an import, is minted in generation G and
    /// held past its request's checks, before it waits for the cell. Another
    /// reset, minted in G too, runs through its first root fence, which
    /// begins G+1, and is held at its close; once it has ended, the cell is
    /// read and the waiting swap let go. Its first root fence then judges
    /// G+1 against its own G.
    #[cfg(unix)]
    async fn check_a_swap_that_waited_behind_another(import: bool) {
        use super::super::metadata::test_hold_next_swap;
        let test = reset_test_state();
        let state = test.state.clone();
        let generation = state.workspace.gate.test_generation();
        let started_with = Arc::downgrade(
            &state
                .workspace
                .test_workspace()
                .expect("the cell holds a workspace"),
        );
        let archive = import.then(|| own_metadata_archive(&state));

        let (held, let_it_go) = test_hold_next_swap(&state.workspace.root);
        let waiting = tokio::spawn({
            let state = state.clone();
            async move { swap_on_its_own_admit(&state, archive.as_deref()).await }
        });
        tokio::time::timeout(STEP_GUARD, held)
            .await
            .expect("the waiting swap reaches its hold")
            .expect("the hold's signal");

        let (entered, at_close) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        install_test_session_close_gate(&state.workspace.root, entered, released);
        let other = tokio::spawn({
            let state = state.clone();
            async move { swap_on_its_own_admit(&state, None).await }
        });
        tokio::time::timeout(STEP_GUARD, at_close)
            .await
            .expect("the other reset reaches its close")
            .expect("the close gate's signal");
        assert_eq!(
            (
                state.workspace.gate.test_generation(),
                state.workspace.gate.test_open()
            ),
            (generation + 1, false),
            "fixture: (the generation, the gate open) once the other reset's first fence closed"
        );
        release
            .send(())
            .expect("the other reset waits at its close");
        let other = tokio::time::timeout(STEP_GUARD, other)
            .await
            .expect("the other reset ends")
            .expect("the other reset's task");
        assert_eq!(other.status(), StatusCode::OK, "the other reset");
        // Read once the other reset has let the cell go, while the waiting
        // swap is still held: no reference is kept, which a swap's drain
        // would wait for.
        let put_there = Arc::downgrade(
            &state
                .workspace
                .test_workspace()
                .expect("the other reset filled the cell"),
        );

        let_it_go
            .send(())
            .expect("the waiting swap waits at its hold");
        let waiting = tokio::time::timeout(STEP_GUARD, waiting)
            .await
            .expect("the waiting swap ends")
            .expect("the waiting swap's task");
        let status = waiting.status();
        let retry_after = waiting
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = axum::body::to_bytes(waiting.into_body(), usize::MAX)
            .await
            .expect("the answer's body");
        let error = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|body| body.get("error")?.as_str().map(str::to_owned));
        let busy_words = if import {
            "workspace busy: in-flight requests still hold the writer lock; retry in a moment"
        } else {
            "workspace busy: in-flight requests still hold the workspace; retry in a moment"
        };
        let current = state
            .workspace
            .test_workspace()
            .expect("the cell holds a workspace");
        assert_eq!(
            (
                status,
                retry_after.as_deref(),
                error.as_deref(),
                std::sync::Weak::ptr_eq(&put_there, &Arc::downgrade(&current)),
                std::sync::Weak::ptr_eq(&started_with, &Arc::downgrade(&current)),
                state.workspace.gate.test_generation(),
                state.workspace.gate.test_open(),
            ),
            (
                StatusCode::CONFLICT,
                Some("1"),
                Some(busy_words),
                true,
                false,
                generation + 1,
                true,
            ),
            "import {import}: (the waiting swap's status, its Retry-After, its words, the cell \
             holding the other reset's workspace, the cell holding the one the test began with, \
             the generation, the gate open)"
        );
    }

    async fn swap_through_router(state: &Arc<AppState>, archive: Option<&[u8]>) -> Response {
        use axum::http::Request;
        use tower::ServiceExt;

        let request = match archive {
            Some(bytes) => Request::post("/api/metadata/import")
                .header("content-type", "multipart/form-data; boundary=import")
                .body(import_body(bytes)),
            None => Request::post("/api/storage/reset")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"mode":"workspace"}"#)),
        };
        tokio::time::timeout(
            STEP_GUARD,
            crate::router(Arc::clone(state)).oneshot(request.expect("swap request")),
        )
        .await
        .expect("the swap ends")
        .expect("infallible router")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_swap_records_its_root_fence_before_every_pass_it_admits() {
        use crate::path_gate::http::{test_support::issued, RowKey};
        use crate::path_gate::op::Source;
        use crate::path_gate::witness::{Entry, Origin};
        use crate::path_gate::Op;
        use crate::route_authority::{OpId, TenantTable, Verb};

        for (op, path) in [
            (OpId::StorageReset, "/api/storage/reset"),
            (OpId::MetadataImport, "/api/metadata/import"),
        ] {
            let test = reset_test_state();
            let state = &test.state;
            let gate = &state.workspace.gate;
            let generation = gate.test_generation();
            let workspace = state.workspace.test_workspace().unwrap();
            workspace.write_text("live.md", "live").unwrap();
            workspace.write_text("recorded.md", "base").unwrap();
            let archive = (op == OpId::MetadataImport).then(|| own_metadata_archive(state));
            crate::path_gate::doc_sessions::leave_dirty_record_in(
                &workspace,
                "recorded.md",
                serde_json::json!([4, [0, " recovered"]]),
            )
            .await;
            let mut live = state
                .workspace
                .docs
                .attach(&workspace, "live.md", "window", None)
                .await
                .unwrap();
            let _frames = live.take_frames();
            // The drain must finish so both the close and the fill run.
            drop(workspace);

            let response = swap_through_router(state, archive.as_deref()).await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let slot = issued(&response);
            assert!(slot.ticket);
            let origin = Some(Origin::Request {
                source: Source::Http {
                    table: TenantTable::Workspace,
                    row: RowKey {
                        verb: Verb::Post,
                        path,
                    },
                    branch: None,
                    nonce: slot.nonce,
                },
                op,
            });
            let log = gate.test_witness();
            let admitted = log.admissions_of(slot.nonce);
            for (pass, key) in [(Op::Close, "live.md"), (Op::Recover, "recorded.md")] {
                assert!(
                    admitted
                        .iter()
                        .any(|record| record.op == pass && record.keys == [key]),
                    "{path} did not admit {pass:?} on {key}: {admitted:?}"
                );
            }
            assert!(admitted
                .iter()
                .all(|record| record.generation == generation + 1));
            let mut expected = vec![Entry::Fence {
                origin,
                expected: Some(generation),
                began: generation + 1,
            }];
            expected.extend(
                admitted
                    .into_iter()
                    .map(|record| Entry::Admission { origin, record }),
            );
            let observed: Vec<_> = log
                .timeline()
                .into_iter()
                .filter(|entry| match entry {
                    Entry::Fence {
                        origin: Some(Origin::Request { source, .. }),
                        ..
                    }
                    | Entry::Admission {
                        origin: Some(Origin::Request { source, .. }),
                        ..
                    } => source.nonce() == slot.nonce,
                    _ => false,
                })
                .collect();
            assert_eq!(observed, expected, "{path}");
            assert_eq!(gate.test_generation(), generation + 1);
            assert!(gate.test_open());
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_view_taken_before_a_busy_restore_is_busy_after_it() {
        use super::super::metadata::{set_test_wait_bounds, TestWaitBounds};
        use crate::state::StateAccessError;

        let test = reset_test_state();
        let state = &test.state;
        let kept = state.workspace.read_view().expect("view before reset");
        kept.still_current().expect("current at the start");
        let (workspace, generation) = kept.pinned_in();
        set_test_wait_bounds(
            &workspace.paths().lock,
            TestWaitBounds {
                drain: Some(Duration::from_millis(50)),
                ..Default::default()
            },
        );
        let response = swap_through_router(state, None).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response.headers()[RETRY_AFTER], "1");
        let restored = state
            .workspace
            .test_workspace()
            .expect("workspace restored");
        assert!(Arc::ptr_eq(workspace, &restored));
        assert!(state.workspace.gate.test_open());
        assert_eq!(state.workspace.gate.test_generation(), generation + 1);
        assert!(matches!(kept.still_current(), Err(StateAccessError::Busy)));
        let fresh = state.workspace.read_view().expect("view after reset");
        fresh.still_current().expect("current after restore");
    }

    /// The owner's generation: a reset or an import admits every pass of its
    /// own in the generation its first root fence began, never in its
    /// request's. A run whose drain a kept reference holds past its bound
    /// restores the cell, and its fill admits the recovery of a record no
    /// session holds in the generation its fence began, then opens the gate
    /// in it. With the reference let go, the next run's closes and its fill's
    /// recoveries are admitted in the generation its own fence began.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_busy_restore_and_a_swap_admit_their_passes_in_the_generation_their_first_fence_began(
    ) {
        use crate::path_gate::Op;
        for import in [false, true] {
            let test = reset_test_state();
            let state = test.state.clone();
            let generation = state.workspace.gate.test_generation();
            let kept = state
                .workspace
                .test_workspace()
                .expect("the cell holds a workspace");
            kept.write_text("live.md", "live").unwrap();
            kept.write_text("recorded.md", "base").unwrap();
            // Taken before the record is left, so the import puts none back.
            let archive = import.then(|| own_metadata_archive(&state));
            // A record of a path no session holds, which the next fill loads.
            crate::path_gate::doc_sessions::leave_dirty_record_in(
                &kept,
                "recorded.md",
                serde_json::json!([4, [0, " recovered"]]),
            )
            .await;
            let mut live = state
                .workspace
                .docs
                .attach(&kept, "live.md", "window", None)
                .await
                .unwrap();
            let _frames = live.take_frames();
            // What a run admitted, by operation: the generation of each of
            // its records of `op`.
            let admitted_by = |from: usize, op: Op| -> Vec<u64> {
                admissions(&state)[from..]
                    .iter()
                    .filter(|record| record.op == op)
                    .map(|record| record.generation)
                    .collect()
            };

            let from = admissions(&state).len();
            let busy = tokio::time::timeout(
                STEP_GUARD,
                swap_on_its_own_admit(&state, archive.as_deref()),
            )
            .await
            .expect("the busy run ends");
            assert_recorded_fill(&state, from, generation + 1);
            assert_eq!(
                (
                    busy.status(),
                    state.workspace.gate.test_generation(),
                    state.workspace.gate.test_open()
                ),
                (StatusCode::CONFLICT, generation + 1, true),
                "import {import}: (the busy run's status, the gate's generation, the gate open)"
            );

            drop(kept);
            let mut tries = 0;
            loop {
                tries += 1;
                let begun = state.workspace.gate.test_generation() + 1;
                let from = admissions(&state).len();
                let response = swap_on_its_own_admit(&state, archive.as_deref()).await;
                let (closes, recoveries) =
                    (admitted_by(from, Op::Close), admitted_by(from, Op::Recover));
                assert!(
                    closes
                        .iter()
                        .chain(&recoveries)
                        .all(|admitted| *admitted == begun),
                    "import {import}: a run whose first fence began {begun} admitted its closes \
                     in {closes:?} and its recoveries in {recoveries:?}"
                );
                if response.status() == StatusCode::OK {
                    assert!(
                        !closes.is_empty(),
                        "import {import}: the run that swapped the cell closed no session"
                    );
                    assert_eq!(
                        (
                            state.workspace.gate.test_generation(),
                            state.workspace.gate.test_open()
                        ),
                        (begun, true),
                        "import {import}: (the generation, the gate open) after the swap"
                    );
                    break;
                }
                // The busy restore's indexer can hold the workspace past one
                // drain: that run is busy, restores the cell and is retried.
                assert_eq!(response.status(), StatusCode::CONFLICT, "import {import}");
                assert!(tries < 10, "import {import}: no run swapped the cell");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    /// Move replay must establish coverage before the loader takes the
    /// recorded path, both in the generation that owns the fill.
    fn assert_recorded_fill(state: &AppState, from: usize, generation: u64) {
        use crate::path_gate::witness::AdmissionRecord;
        use crate::path_gate::Op;
        let recovered: Vec<_> = admissions(state)
            .into_iter()
            .skip(from)
            .filter(|record| record.op == Op::Recover)
            .collect();
        assert_eq!(
            recovered,
            [vec![], vec!["recorded.md".to_owned()]].map(|keys| AdmissionRecord {
                op: Op::Recover,
                keys,
                generation,
            })
        );
    }

    /// Whether `state`'s cell holds no workspace, read once no ask for the
    /// workspace holds it: an owed ask takes the cell's write guard for each
    /// of its tries.
    async fn cell_is_empty(state: &AppState) -> bool {
        tokio::time::timeout(STEP_GUARD, async {
            loop {
                if let Ok(cell) = state.workspace.cell.try_read() {
                    return cell.is_none();
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the cell is let go between the asks")
    }

    /// Whether the tenant owes its cell a workspace.
    fn owed(state: &AppState) -> bool {
        state.workspace.reopen_owed.load(Ordering::SeqCst)
    }

    /// Until `done` holds, looked at every few milliseconds, or
    /// [`STEP_GUARD`] has passed: whether it held.
    async fn within_the_guard(mut done: impl FnMut() -> bool) -> bool {
        tokio::time::timeout(STEP_GUARD, async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok()
    }

    /// Stands in for a reset's two calls to chan-workspace: the reset is
    /// chan-workspace's own, the reset's own reopen opens the workspace, and
    /// every later open, an owed ask's, is refused until the test lets the
    /// opens through. The workspace the reset's reopen opened is kept
    /// weakly, to tell when it is let go.
    #[derive(Default)]
    struct OpensHeldPastTheFirst {
        opens: AtomicUsize,
        let_through: std::sync::atomic::AtomicBool,
        first: std::sync::Mutex<Option<std::sync::Weak<Workspace>>>,
    }

    impl ResetWorkspaceOps for OpensHeldPastTheFirst {
        fn reset_workspace(
            &self,
            tenant: &TenantWorkspace,
            mode: ResetMode,
        ) -> chan_workspace::Result<ResetReport> {
            tenant.library.reset_workspace(&tenant.root, mode)
        }

        fn open_workspace(
            &self,
            tenant: &TenantWorkspace,
        ) -> chan_workspace::Result<Arc<Workspace>> {
            let open = self.opens.fetch_add(1, Ordering::SeqCst) + 1;
            if open > 1 && !self.let_through.load(Ordering::SeqCst) {
                return Err(chan_workspace::ChanError::Io(
                    "the test holds the open".into(),
                ));
            }
            let workspace = tenant.library.open_workspace(&tenant.root)?;
            if open == 1 {
                *self.first.lock().unwrap() = Some(Arc::downgrade(&workspace));
            }
            Ok(workspace)
        }
    }

    /// A fill whose reopening fence finds the gate past the generation its
    /// owner's first fence began (a hook inside the fill begins another, as
    /// only a root fence could) puts nothing in the cell: the reset answers
    /// 500, the cell is empty and the gate closed, the tenant owes its cell a
    /// workspace, and what the fill started is let go: its indexer, the
    /// index channel's one receiver beside a cell, and its watcher with its
    /// cell, which held the workspace the reset reopened. Once the opens are
    /// let through, an owed ask fills the cell and opens the gate.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fill_handed_a_stale_generation_at_its_reopening_fence_answers_500_and_stays_owed() {
        let test = reset_test_state();
        let state = test.state.clone();
        let generation = state.workspace.gate.test_generation();
        assert_eq!(
            state.index_events_tx.receiver_count(),
            1,
            "fixture: the cell's indexer is the index channel's one receiver"
        );
        let ops = Arc::new(OpensHeldPastTheFirst::default());
        on_test_cell_fill(&state.workspace.root, {
            let gate = Arc::clone(&state.workspace.gate);
            move || gate.test_advance_generation()
        });

        let error = perform_reset_with(&state, ResetMode::State, Arc::clone(&ops), generation)
            .await
            .expect_err("the fill met another generation");
        assert!(matches!(error, ResetError::LateStale), "{error:?}");
        assert_eq!(
            err_from_reset(&error).status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            (
                cell_is_empty(&state).await,
                state.workspace.gate.test_open(),
                state.workspace.gate.test_generation(),
                owed(&state),
            ),
            (true, false, generation + 2, true),
            "(the cell empty, the gate open, the generation, a workspace owed)"
        );
        let reopened = ops
            .first
            .lock()
            .unwrap()
            .clone()
            .expect("the reset's own reopen opened the workspace");
        let let_go = within_the_guard(|| {
            reopened.strong_count() == 0 && state.index_events_tx.receiver_count() == 0
        })
        .await;
        assert!(
            let_go,
            "what the fill started outlived its late stale: {} references to the workspace it \
             was handed, {} receivers of the index channel",
            reopened.strong_count(),
            state.index_events_tx.receiver_count()
        );
        assert!(
            cell_is_empty(&state).await && owed(&state),
            "an ask filled the cell while every open was refused"
        );

        ops.let_through.store(true, Ordering::SeqCst);
        let filled =
            within_the_guard(|| state.workspace.test_workspace().is_ok() && !owed(&state)).await;
        assert!(
            filled,
            "no owed ask filled the cell once the opens were let through"
        );
        assert!(
            state.workspace.gate.test_open(),
            "the owed fill opened the gate"
        );
    }

    /// A restore whose recovery load is stale starts nothing: a reset held
    /// at its close while another generation begins finds its close pass
    /// refused (the pass is admitted in the generation its first fence
    /// began, G+1, and the gate is in G+2) and restores the cell, and that
    /// fill answers before its load. No watcher is registered, so a failure
    /// injected for the next one is still there, no indexer subscribes to
    /// the index channel, the reset answers 500 and the tenant owes its cell
    /// a workspace. Every open fails, so no ask fills the cell meanwhile.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fill_whose_recovery_load_is_stale_starts_no_watcher_and_no_indexer() {
        use super::super::metadata::take_test_watch_registration_failure;
        let test = reset_test_state();
        let state = test.state.clone();
        let generation = state.workspace.gate.test_generation();
        // A live session, which the close pass is refused over. No reference
        // to the workspace is kept: one would hold the reset's drain.
        let mut live = {
            let workspace = state
                .workspace
                .test_workspace()
                .expect("the cell holds a workspace");
            workspace.write_text("live.md", "live").unwrap();
            state
                .workspace
                .docs
                .attach(&workspace, "live.md", "window", None)
                .await
                .unwrap()
        };
        let _frames = live.take_frames();
        inject_test_watch_registration_failure(&state.workspace.root);
        let (entered, at_close) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        install_test_session_close_gate(&state.workspace.root, entered, released);
        let ops = FaultingResetWorkspaceOps::failing_open(usize::MAX);

        let resetting = tokio::spawn(crate::path_gate::top_level({
            let state = state.clone();
            async move { perform_reset_with(&state, ResetMode::State, ops, generation).await }
        }));
        tokio::time::timeout(STEP_GUARD, at_close)
            .await
            .expect("the reset reaches its close")
            .expect("the close gate's signal");
        assert_eq!(
            state.workspace.gate.test_generation(),
            generation + 1,
            "fixture: the reset's first fence began a generation"
        );
        state.workspace.gate.test_advance_generation();
        release.send(()).expect("the reset waits at its close");
        let error = tokio::time::timeout(STEP_GUARD, resetting)
            .await
            .expect("the reset ends")
            .expect("the reset's task")
            .expect_err("the restore met another generation");

        assert!(matches!(error, ResetError::LateStale), "{error:?}");
        assert_eq!(
            (
                err_from_reset(&error).status(),
                take_test_watch_registration_failure(&state.workspace.root),
                within_the_guard(|| state.index_events_tx.receiver_count() == 0).await,
                cell_is_empty(&state).await,
                state.workspace.gate.test_open(),
                owed(&state),
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                true,
                true,
                true,
                false,
                true
            ),
            "(the status, the injected watcher failure unconsumed, no receiver left, the cell \
             empty, the gate open, a workspace owed)"
        );
    }

    /// An owed ask is its own owner: its own first root fence, had once its
    /// reopen has succeeded, begins a generation, and its fill is admitted in
    /// it. The reset's own reopen and its retry are refused, so the reset
    /// leaves the cell owed in G+1, the generation its first fence began; the
    /// ask then fills the cell in G+2, admitting the recovery of a record no
    /// session holds there, and opens the gate in it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_owed_ask_fills_the_cell_in_a_generation_of_its_own() {
        let test = reset_test_state();
        let state = test.state.clone();
        let generation = state.workspace.gate.test_generation();
        {
            let workspace = state
                .workspace
                .test_workspace()
                .expect("the cell holds a workspace");
            workspace.write_text("recorded.md", "base").unwrap();
            crate::path_gate::doc_sessions::leave_dirty_record_in(
                &workspace,
                "recorded.md",
                serde_json::json!([4, [0, " recovered"]]),
            )
            .await;
        }
        let ops = FaultingResetWorkspaceOps::failing_open(2);
        let from = admissions(&state).len();

        let result =
            perform_reset_with(&state, ResetMode::State, Arc::clone(&ops), generation).await;
        assert!(
            matches!(result, Err(ResetError::Core(_))),
            "the reset's own reopen was refused: {:?}",
            result.as_ref().err()
        );
        let filled =
            within_the_guard(|| state.workspace.test_workspace().is_ok() && !owed(&state)).await;
        assert!(filled, "no owed ask filled the cell");
        assert_recorded_fill(&state, from, generation + 2);
        assert_eq!(
            (
                state.workspace.gate.test_generation(),
                state.workspace.gate.test_open()
            ),
            (generation + 2, true),
            "(the generation, the gate open)"
        );
    }

    /// The session window every request of the tests below names, and the
    /// layout blob a write carries.
    #[cfg(unix)]
    const WINDOW: &str = "w-1";
    #[cfg(unix)]
    const LAYOUT: &[u8] = br#"{"saved":true}"#;

    /// The admit of a layout write for [`WINDOW`] that a real request to
    /// `state`'s session row yields: minted by the row's mint, taken by its
    /// extractor in a handler registered at the row through a real assembly,
    /// and resolved to the workspace tenant's arm.
    #[cfg(unix)]
    async fn put_session_admit(
        state: &Arc<AppState>,
    ) -> crate::path_gate::op::Admit<crate::path_gate::op::SessionPut> {
        use crate::path_gate::endpoint::PutSession;
        use crate::path_gate::http::sessions::ByTenant;
        use crate::path_gate::http::Assembly;
        use crate::route_authority::TenantTable;
        use tower::ServiceExt;
        let (handed, row) = tokio::sync::oneshot::channel();
        let handed = Arc::new(std::sync::Mutex::new(Some(handed)));
        let capture = move |row: Row<PutSession>| {
            let handed = Arc::clone(&handed);
            async move {
                let handed = handed.lock().unwrap().take().expect("one request");
                let _ = handed.send(row);
            }
        };
        let mut assembly = Assembly::new(&state.workspace, TenantTable::Workspace);
        let response = assembly
            .put("/api/session", capture)
            .with_state(Arc::clone(state))
            .oneshot(
                axum::http::Request::put("/api/session")
                    .body(axum::body::Body::empty())
                    .expect("request"),
            )
            .await
            .expect("infallible router");
        assert_eq!(response.status(), StatusCode::OK);
        let row = row.await.expect("the handler took the row");
        let uri: axum::http::Uri = format!("/api/session?w={WINDOW}&client=c-1")
            .parse()
            .expect("a request target");
        let axum::extract::Query(query) =
            axum::extract::Query::<crate::routes::sessions::SessionQuery>::try_from_uri(&uri)
                .expect("a session query");
        match row
            .resolve((query, axum::body::Bytes::from_static(LAYOUT)))
            .await
        {
            ByTenant::Workspace(admit) => admit,
            ByTenant::Terminal(_) | ByTenant::Refused(_) => {
                panic!("the workspace's row gives the operation's admit")
            }
        }
    }

    /// A workspace-mode reset of `state` held in its drain, past its first
    /// root fence: a reference to the workspace it let go is kept, which its
    /// drain waits for, and its drain's bound is lengthened past the test.
    /// Answers the reset's task, whose drain ends once the reference is
    /// dropped, and the reference.
    #[cfg(unix)]
    async fn a_reset_held_in_its_drain(
        state: &Arc<AppState>,
    ) -> (tokio::task::JoinHandle<Response>, Arc<Workspace>) {
        use super::super::metadata::{set_test_wait_bounds, TestWaitBounds};
        let kept = state
            .workspace
            .test_workspace()
            .expect("the cell holds a workspace");
        set_test_wait_bounds(
            &kept.paths().lock,
            TestWaitBounds {
                drain: Some(Duration::from_secs(120)),
                ..TestWaitBounds::default()
            },
        );
        let generation = state.workspace.gate.test_generation();
        let resetting = tokio::spawn({
            let state = Arc::clone(state);
            async move { swap_on_its_own_admit(&state, None).await }
        });
        let fenced =
            within_the_guard(|| state.workspace.gate.test_generation() == generation + 1).await;
        assert!(
            fenced,
            "fixture: the reset's first fence began a generation"
        );
        (resetting, kept)
    }

    /// What `state` holds for [`WINDOW`], and what its gate recorded: whether
    /// the window is marked persisted, the blob the store of `workspace` and
    /// the tenant's in-memory map keep for it, and how many effect and
    /// admission records the gate has.
    #[cfg(unix)]
    fn window_and_records(
        state: &AppState,
        workspace: &Workspace,
    ) -> (bool, Option<Vec<u8>>, Option<Vec<u8>>, usize, usize) {
        let log = state.workspace.gate.test_witness();
        (
            state.terminal_sessions.is_window_persisted(WINDOW),
            workspace.get_session(WINDOW).expect("the session store"),
            state
                .ephemeral_sessions
                .lock()
                .unwrap()
                .get(WINDOW)
                .cloned(),
            log.effects().len(),
            log.admissions().len(),
        )
    }

    /// A layout write minted in G, before a reset's first root fence began
    /// G+1, handed to its operation while the reset is held in its drain: a
    /// stale sample, answered 503 `path_busy` with `Retry-After`, with no
    /// window marked, no blob written anywhere and nothing recorded. The
    /// reset then completes.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_request_minted_before_a_resets_first_fence_is_refused_during_its_drain() {
        let test = reset_test_state();
        let state = test.state.clone();
        let admit = put_session_admit(&state).await;
        let (resetting, kept) = a_reset_held_in_its_drain(&state).await;

        let refused = match crate::path_gate::top_level(
            state.workspace.op_session_put(&state, admit),
        )
        .await
        {
            Ok(_) => panic!("a write minted before the reset's first fence ran"),
            Err(refused) => refused,
        };
        let response = refused.into_response();
        let status = response.status();
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the answer's body");
        let code = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|body| body.get("code")?.as_str().map(str::to_owned));
        assert_eq!(
            (status, retry_after.as_deref(), code.as_deref()),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("1"),
                Some("path_busy")
            ),
            "(the status, its Retry-After, its code)"
        );
        assert_eq!(
            window_and_records(&state, &kept),
            (false, None, None, 0, 0),
            "(the window marked, the store's blob, the in-memory blob, effect records, \
             admission records)"
        );

        drop(kept);
        let done = tokio::time::timeout(STEP_GUARD, resetting)
            .await
            .expect("the reset ends once its drain does")
            .expect("the reset's task");
        assert_eq!(done.status(), StatusCode::OK, "the reset completes");
    }

    /// A layout write through the tenant's router while a reset is held in
    /// its drain is minted in G+1, the generation the reset's first fence
    /// began, with the gate closed and the cell held: it takes the busy
    /// fallback, 204 as with no reset, its window marked and its blob in the
    /// tenant's in-memory map, with no path admitted and no effect recorded.
    /// The reset then completes.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_request_minted_during_a_resets_drain_takes_the_busy_fallback() {
        use tower::ServiceExt;
        let test = reset_test_state();
        let state = test.state.clone();
        let (resetting, kept) = a_reset_held_in_its_drain(&state).await;

        let response = crate::router(Arc::clone(&state))
            .oneshot(
                axum::http::Request::put(format!("/api/session?w={WINDOW}&client=c-1"))
                    .body(axum::body::Body::from(LAYOUT))
                    .expect("request"),
            )
            .await
            .expect("infallible router");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            window_and_records(&state, &kept),
            (true, None, Some(LAYOUT.to_vec()), 0, 0),
            "(the window marked, the store's blob, the in-memory blob, effect records, \
             admission records)"
        );

        drop(kept);
        let done = tokio::time::timeout(STEP_GUARD, resetting)
            .await
            .expect("the reset ends once its drain does")
            .expect("the reset's task");
        assert_eq!(done.status(), StatusCode::OK, "the reset completes");
    }

    /// The reset's row, a row of one typed operation, through the tenant's
    /// own router over a real workspace: what a reset admits at the gate,
    /// what a request the settings guard refuses never reaches, and what an
    /// admit another tenant minted is answered. No flusher, reconciler or
    /// reaper runs on these tenants, so a tenant's admission log holds what
    /// its requests and its fixture admitted and nothing else.
    mod typed_ops {
        use super::*;
        use axum::body::Body;
        use axum::http::Request;
        use serde_json::{json, Value};
        use tower::ServiceExt;

        use crate::path_gate::endpoint::PostStorageReset;
        use crate::path_gate::http::test_support::{issued, minted_admit};
        use crate::path_gate::http::MintWitness;
        use crate::path_gate::witness::AdmissionRecord;
        use crate::path_gate::{top_level, Op};

        /// A workspace-mode reset through the tenant's whole router: the
        /// answer as the router gave it, with what the row's mint left on
        /// it.
        async fn reset_through_router(state: &Arc<AppState>) -> Response {
            crate::router(Arc::clone(state))
                .oneshot(
                    Request::post("/api/storage/reset")
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"mode":"workspace"}"#))
                        .expect("request"),
                )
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

        /// One admission the gate granted: `op` over the key `path`, in
        /// `generation`.
        fn admission(op: Op, path: &str, generation: u64) -> AdmissionRecord {
            AdmissionRecord {
                op,
                keys: vec![path.to_owned()],
                generation,
            }
        }

        /// [`reset_test_state`] on a serve whose settings are locked.
        fn settings_locked_state() -> ResetTestState {
            let ResetTestState {
                _config,
                _root,
                state,
            } = reset_test_state();
            let state = Arc::into_inner(state).expect("the fixture's state has one owner");
            ResetTestState {
                _config,
                _root,
                state: Arc::new(AppState {
                    settings_disabled: true,
                    ..state
                }),
            }
        }

        /// A reset on a serve whose settings are locked is refused 403 by
        /// the settings guard, outside the row's mint: it is issued nothing,
        /// the cell holds the workspace it held, and the gate is open in the
        /// generation it was in with nothing admitted.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_reset_the_settings_guard_refuses_is_never_minted() {
            let test = settings_locked_state();
            let state = test.state.clone();
            let generation = state.workspace.gate.test_generation();
            let workspace = state
                .workspace
                .test_workspace()
                .expect("the cell holds a workspace");
            let response = reset_through_router(&state).await;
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

        /// A reset through the tenant's own router, with one document
        /// attached that holds unwritten text, runs on its row's ticket and
        /// swaps the cell: the gate is open again one generation on, over
        /// another workspace, the document's text is in its file and its
        /// attachment heard `closed` with the reset's reason. Past the
        /// fixture's attach, in the generation the request was minted in,
        /// the reset admits the document's path three times as a close, each
        /// in the generation its first fence began: the record pass before
        /// anything closes, then the close's own record step and the close.
        /// The closing flush wrote the text, so no record is left for the
        /// fill to load and nothing is admitted as a recovery.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_reset_through_the_tenants_router_swaps_the_cell_under_its_ticket() {
            let test = reset_test_state();
            let state = test.state.clone();
            let generation = state.workspace.gate.test_generation();
            // No reference to the workspace is kept across the reset: one
            // would hold its drain.
            let (mut doc, replaced) = {
                let workspace = state
                    .workspace
                    .test_workspace()
                    .expect("the cell holds a workspace");
                workspace.write_text("live.md", "original").unwrap();
                let doc = state
                    .workspace
                    .docs
                    .attach(&workspace, "live.md", "window", None)
                    .await
                    .unwrap();
                (doc, Arc::downgrade(&workspace))
            };
            let mut frames = doc.take_frames();
            doc.session()
                .apply_replace("writer", "dirty content")
                .unwrap();

            let response = reset_through_router(&state).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(issued(&response).ticket, "the row holds a ticket");
            let answer = body_json(response).await;
            assert!(answer["removed_entries"].is_u64(), "{answer}");

            assert_eq!(
                state.workspace.gate.test_generation(),
                generation + 1,
                "the reset's first fence began one generation"
            );
            assert!(
                state.workspace.gate.test_open(),
                "the fill opened the gate again"
            );
            assert!(
                replaced.upgrade().is_none(),
                "the cell holds another workspace than it held"
            );
            assert_eq!(
                state
                    .workspace
                    .test_workspace()
                    .expect("the cell holds a workspace")
                    .read_text("live.md")
                    .unwrap(),
                "dirty content"
            );
            assert!(state.workspace.docs.get("live.md").is_none());
            assert!(
                std::iter::from_fn(|| frames.try_recv().ok()).any(|frame| {
                    let frame: Value = serde_json::from_str(&frame).unwrap();
                    frame["type"] == "closed" && frame["reason"] == "reset"
                }),
                "the attachment heard its session closed by the reset"
            );
            assert_eq!(
                admissions(&state),
                [
                    admission(Op::Attach, "live.md", generation),
                    admission(Op::Close, "live.md", generation + 1),
                    admission(Op::Close, "live.md", generation + 1),
                    admission(Op::Close, "live.md", generation + 1),
                    AdmissionRecord {
                        op: Op::Recover,
                        keys: vec![],
                        generation: generation + 1,
                    },
                ]
            );
        }

        /// The reset's input, as its row's handler binds it.
        fn reset_input() -> ResetBody {
            ResetBody {
                mode: ResetModeView::Workspace,
            }
        }

        /// Two tenants in one generation: a reset's admit one minted, handed
        /// to the other's operation, is refused as an invariant broken, and
        /// neither tenant's gate leaves its generation, closes or admits
        /// anything: the cell holds the workspace it held. The tenant's own
        /// admit, minted the same way, resets it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_reset_admit_minted_by_another_tenant_is_refused() {
            let (our_test, their_test) = (reset_test_state(), reset_test_state());
            let (ours, theirs) = (our_test.state.clone(), their_test.state.clone());
            let generation = ours.workspace.gate.test_generation();
            assert_eq!(generation, theirs.workspace.gate.test_generation());
            let held = Arc::downgrade(
                &ours
                    .workspace
                    .test_workspace()
                    .expect("the cell holds a workspace"),
            );
            let foreign =
                minted_admit::<PostStorageReset>(&theirs, "/api/storage/reset", reset_input())
                    .await;
            let response = top_level(ours.workspace.op_storage_reset(&ours, foreign)).await;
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

            let own =
                minted_admit::<PostStorageReset>(&ours, "/api/storage/reset", reset_input()).await;
            let response = top_level(ours.workspace.op_storage_reset(&ours, own)).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(ours.workspace.gate.test_generation(), generation + 1);
            assert!(ours.workspace.gate.test_open());
            assert_eq!(theirs.workspace.gate.test_generation(), generation);
        }

        /// Two tenants in one generation: a reset's admit the tenant minted
        /// itself, handed to its own operation with the other tenant's
        /// state, is refused as an invariant broken before the workspace is
        /// looked for: neither tenant's gate leaves its generation, closes
        /// or admits anything, and each cell holds the workspace it held.
        /// The same admit's like, with the tenant's own state, resets that
        /// tenant alone. No route hands an operation another tenant's
        /// state; the test does.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_reset_runs_on_no_other_tenants_state() {
            let (our_test, their_test) = (reset_test_state(), reset_test_state());
            let (ours, theirs) = (our_test.state.clone(), their_test.state.clone());
            let generation = ours.workspace.gate.test_generation();
            assert_eq!(generation, theirs.workspace.gate.test_generation());
            let held = |state: &Arc<AppState>| {
                Arc::downgrade(
                    &state
                        .workspace
                        .test_workspace()
                        .expect("the cell holds a workspace"),
                )
            };
            let (our_held, their_held) = (held(&ours), held(&theirs));
            let own =
                minted_admit::<PostStorageReset>(&ours, "/api/storage/reset", reset_input()).await;
            let response = top_level(ours.workspace.op_storage_reset(&theirs, own)).await;
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(
                body_json(response).await,
                json!({"error": "operation identity mismatch"})
            );
            for (name, state, held) in
                [("ours", &ours, &our_held), ("theirs", &theirs, &their_held)]
            {
                assert_eq!(state.workspace.gate.test_generation(), generation, "{name}");
                assert!(state.workspace.gate.test_open(), "{name}");
                assert_eq!(admissions(state), [], "{name}");
                assert!(
                    held.upgrade().is_some_and(|workspace| Arc::ptr_eq(
                        &workspace,
                        &state
                            .workspace
                            .test_workspace()
                            .expect("the cell holds a workspace")
                    )),
                    "{name}: the cell holds the workspace it held"
                );
            }

            let own =
                minted_admit::<PostStorageReset>(&ours, "/api/storage/reset", reset_input()).await;
            let response = top_level(ours.workspace.op_storage_reset(&ours, own)).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(ours.workspace.gate.test_generation(), generation + 1);
            assert!(ours.workspace.gate.test_open());
            assert_eq!(theirs.workspace.gate.test_generation(), generation);
            assert!(theirs.workspace.gate.test_open());
        }
    }
}

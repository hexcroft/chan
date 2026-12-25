//! Process-owned admission for bulk transfer work.
//!
//! Bulk transfers must never draw from the blocking pool that editor saves and
//! terminal spawns queue on, so this lane owns dedicated threads instead. The
//! bound is server-side on purpose: a browser, a second window, `curl`, MCP,
//! and a shell inside a chan terminal all reach the same allocation, so no
//! client can widen it by not asking.
//!
//! Ownership is split in two because a queued job can capture a handle to the
//! lane it is queued on. [`BulkTransferLane`] is the lifecycle object and owns
//! the worker threads; [`BulkTransferTenant`] is the job-visible handle and can
//! reach neither. Without that split, `BulkTransferLane -> SharedLane ->
//! WorkItem -> BulkTransferTenant -> BulkTransferLane` closes a cycle, and the
//! last owner can drop on a worker thread that is then asked to join itself.

use std::collections::VecDeque;
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::JoinHandle;
use std::time::Duration;

use tokio::sync::{oneshot, watch};

/// Bulk jobs executing at once, and therefore the worker-thread count.
pub const ACTIVE_CAPACITY: usize = 2;

/// Jobs allowed to wait behind the active set, process-wide.
pub const WAITING_CAPACITY: usize = 32;

/// `Retry-After` seconds carried by a refusal at the bound.
pub const RETRY_AFTER_SECS: u64 = 1;

/// Explicit blocking-thread ceiling for repository-owned multithread runtimes
/// that can execute transfer work. Tokio's default is 512, which is a pool
/// large enough to make the isolation this lane provides meaningless: the
/// point of a dedicated lane is that bulk work cannot expand into the threads
/// interactive work needs.
pub const MAX_BLOCKING_THREADS: usize = 32;

static METRIC_QUEUED: chan_metrics::Counter = chan_metrics::Counter::new();
static METRIC_RUNNING: chan_metrics::Counter = chan_metrics::Counter::new();
static METRIC_FINISHED: chan_metrics::Total = chan_metrics::Total::new();
static METRIC_CANCELLED: chan_metrics::Total = chan_metrics::Total::new();
static METRIC_STALLED: chan_metrics::Total = chan_metrics::Total::new();
static METRIC_PANICKED: chan_metrics::Total = chan_metrics::Total::new();
static METRIC_REFUSED: chan_metrics::Total = chan_metrics::Total::new();

pub(crate) fn metrics() -> crate::metrics::Transfers {
    crate::metrics::Transfers {
        queued: METRIC_QUEUED.snapshot().active,
        running: METRIC_RUNNING.snapshot().active,
        worker_capacity: ACTIVE_CAPACITY,
        queue_capacity: WAITING_CAPACITY,
        finished: METRIC_FINISHED.get(),
        cancelled: METRIC_CANCELLED.get(),
        stalled: METRIC_STALLED.get(),
        panicked: METRIC_PANICKED.get(),
        refused: METRIC_REFUSED.get(),
    }
}

struct JobMetrics {
    cancel: Arc<AtomicU8>,
    queued: Option<chan_metrics::Guard<'static>>,
    running: Option<chan_metrics::Guard<'static>>,
    panicked: bool,
}

impl JobMetrics {
    fn start(&mut self) {
        self.queued = None;
        self.running = Some(METRIC_RUNNING.enter());
    }
}

impl Drop for JobMetrics {
    fn drop(&mut self) {
        let total = if self.panicked {
            &METRIC_PANICKED
        } else {
            match self.cancel.load(Ordering::SeqCst) {
                STALLED => &METRIC_STALLED,
                CANCELLED | CLIENT_CANCELLED => &METRIC_CANCELLED,
                _ if self.running.is_some() => &METRIC_FINISHED,
                _ => &METRIC_CANCELLED,
            }
        };
        total.increment();
        #[cfg(test)]
        test_support::record_counted(&self.cancel, total);
    }
}

/// Opaque per-tenant identity. Deliberately carries no workspace path, window
/// id, or user-facing name: it exists so one tenant's queue positions can be
/// computed without any tenant learning that another exists.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TenantId(u64);

/// Refusal at the bound. Routes render this as HTTP 503 with `Retry-After`.
#[derive(Debug, PartialEq, Eq)]
pub struct BulkFull;

impl BulkFull {
    /// Seconds a refused caller should wait before retrying.
    pub fn retry_after_secs(&self) -> u64 {
        RETRY_AFTER_SECS
    }
}

impl axum::response::IntoResponse for BulkFull {
    /// 503 rather than 429: the machine is saturated, not the caller. The
    /// rendering lives with the policy so every transfer route refuses
    /// identically and no route can invent its own status or retry hint.
    fn into_response(self) -> axum::response::Response {
        (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            [(
                axum::http::header::RETRY_AFTER,
                self.retry_after_secs().to_string(),
            )],
            axum::Json(serde_json::json!({
                "error": "too many transfers in progress; retry shortly"
            })),
        )
            .into_response()
    }
}

/// What a submitted job produced.
#[derive(Debug, PartialEq, Eq)]
pub enum BulkOutcome<T> {
    Done(T),
    /// The job was cancelled, shut down, or panicked. Callers cannot
    /// distinguish those, and should not: all three mean no result exists.
    Cancelled,
    /// An explicit client request ended the upload before finalization.
    ClientCancelled,
    /// The job ended at its no-progress bound: its client stopped sending or
    /// reading. No result exists, as for `Cancelled`. An upload's stall is
    /// the client's own end and is answered as the client's; a download's
    /// comes after its status line and ends its body as a cancel does.
    Stalled,
}

/// Where a job stands. A job ends once: every transition is made from
/// `RUNNING`, so the first reason that ends a job is the one it reports.
const RUNNING: u8 = 0;
const CANCELLED: u8 = 1;
const STALLED: u8 = 2;
const CLIENT_CANCELLED: u8 = 3;
const FINALIZING: u8 = 4;

/// End a running job for `reason`; a job that has already ended keeps the
/// reason it ended for.
fn end_job(state: &AtomicU8, reason: u8) -> bool {
    state
        .compare_exchange(RUNNING, reason, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

/// Cooperative cancellation signal handed to a running job. Bulk work is
/// chunked, so a job checks this between chunks rather than being killed.
///
/// Cloneable because the check usually happens inside a writer or reader the
/// job hands to a library, not in the job closure itself.
#[derive(Clone)]
pub struct BulkCancel(Arc<AtomicU8>, Duration);

#[derive(Default)]
struct ChannelWake {
    notified: Mutex<bool>,
    ready: Condvar,
}

impl ChannelWake {
    fn wait(&self, timeout: Duration) -> bool {
        let notified = self.notified.lock().unwrap_or_else(|e| e.into_inner());
        // Retain a wake delivered between Poll::Pending and parking. The
        // predicate also keeps spurious notifications from consuming the wait.
        let (mut notified, _) = self
            .ready
            .wait_timeout_while(notified, timeout, |notified| !*notified)
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *notified)
    }
}

impl Wake for ChannelWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        *self.notified.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.ready.notify_one();
    }
}

impl BulkCancel {
    /// True when cancellation or a stall won before finalization.
    pub fn is_cancelled(&self) -> bool {
        matches!(
            self.0.load(Ordering::SeqCst),
            CANCELLED | STALLED | CLIENT_CANCELLED
        )
    }

    /// Claim publication before leaving an upload's streaming callback.
    /// A successful claim preserves the writer's result through later closes
    /// and shutdowns; a cancellation that won first keeps the temp uncommitted.
    pub(crate) fn begin_finalization(&self) -> std::io::Result<()> {
        if end_job(&self.0, FINALIZING) || self.0.load(Ordering::SeqCst) == FINALIZING {
            Ok(())
        } else {
            self.check_cancelled()
        }
    }

    pub(crate) fn is_stalled(&self) -> bool {
        self.0.load(Ordering::SeqCst) == STALLED
    }

    pub(crate) fn stall_timeout(&self) -> Duration {
        self.1
    }

    fn check_cancelled(&self) -> std::io::Result<()> {
        if self.is_cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "transfer cancelled",
            ));
        }
        Ok(())
    }

    /// Park until channel readiness, cancellation or the no-progress bound.
    /// Each successful operation starts a fresh budget.
    fn wait_for_progress<F: Future>(&self, future: F) -> std::io::Result<F::Output> {
        let started = std::time::Instant::now();
        let wake = Arc::new(ChannelWake::default());
        let waker = Waker::from(wake.clone());
        let mut context = Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        loop {
            self.check_cancelled()?;
            if let Poll::Ready(result) = future.as_mut().poll(&mut context) {
                return Ok(result);
            }
            let remaining = self.1.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                end_job(&self.0, STALLED);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "transfer stalled without channel progress",
                ));
            }
            // Lane Drop cancels and joins these threads synchronously, even
            // from a current-thread runtime. A std-clock wait observes cancel
            // without needing that runtime's timer driver to make progress.
            wake.wait(remaining.min(Duration::from_millis(100)));
        }
    }

    pub(crate) fn send<T>(
        &self,
        tx: &tokio::sync::mpsc::Sender<T>,
        value: T,
    ) -> std::io::Result<()> {
        self.check_cancelled()?;
        match tx.try_send(value) {
            Ok(()) => Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Full(value)) => {
                let permit = self.wait_for_progress(tx.reserve())?.map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "client disconnected")
                })?;
                permit.send(value);
                Ok(())
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "client disconnected",
            )),
        }
    }

    pub(crate) fn recv<T>(
        &self,
        rx: &mut tokio::sync::mpsc::Receiver<T>,
    ) -> std::io::Result<Option<T>> {
        self.check_cancelled()?;
        match rx.try_recv() {
            Ok(value) => Ok(Some(value)),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => self.wait_for_progress(rx.recv()),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => Ok(None),
        }
    }
}

/// Delivery of one job's result, deferred so the worker can release its slot
/// and promote queued work before running it.
type BulkCompletion = Box<dyn FnOnce() + Send + 'static>;

enum WorkDispatch<'a> {
    Run(&'a BulkCancel),
    Abort,
}

/// What a worker does with a job's slot once its work returns.
enum Finished {
    /// The job is over: the slot is released, then the result delivered.
    Release(BulkCompletion),
    /// The job parked. Its slot stays taken and is handed, as a
    /// [`HeldSlot`], to the value the delivery carries to the caller.
    Park(Box<dyn FnOnce(HeldSlot) -> BulkCompletion + Send + 'static>),
}

type WorkFn = Box<dyn FnOnce(WorkDispatch<'_>) -> Finished + Send + 'static>;

/// A later phase of a parked job, which ends the job or parks it again, or
/// the removal of what it staged: work that runs on a slot its job already
/// holds.
type ResumedWork = Box<dyn FnOnce() -> Finished + Send + 'static>;

struct QueuedJob {
    metrics: JobMetrics,
    id: u64,
    tenant: TenantId,
    cancel: Arc<AtomicU8>,
    stall_timeout: Duration,
    work: WorkFn,
}

struct ActiveJob {
    id: u64,
    cancel: Arc<AtomicU8>,
}

struct ResumedJob {
    metrics: JobMetrics,
    id: u64,
    /// The job's state and its stall bound, which the slot keeps where the
    /// work parks the job again.
    state: Arc<AtomicU8>,
    stall_timeout: Duration,
    work: ResumedWork,
}

struct LaneInner {
    queue: VecDeque<QueuedJob>,
    /// Jobs that hold a slot: running on a worker, or parked between two of
    /// their phases. Admission counts both, so a parked job's staged body is
    /// one of the bodies the bound allows.
    active: Vec<ActiveJob>,
    /// Parked jobs sent back to a worker. They are taken before `queue` and
    /// whatever `active` holds, because each already owns its slot, so no
    /// queued job takes a worker ahead of them. A parked job occupies no
    /// worker, but a worker can still be delivering the result of a job that
    /// released its slot: resumed work can wait for that delivery to end.
    resumed: VecDeque<ResumedJob>,
    shutdown: bool,
    next_id: u64,
}

/// Admission state shared by the lifecycle owner, the tenants, and the
/// workers. Holds no thread handle, which is what keeps a captured tenant from
/// reaching the join set.
struct SharedLane {
    inner: Mutex<LaneInner>,
    wake: Condvar,
    /// Bumped on every change to queue shape. Watchers recompute their own
    /// rank from it rather than being handed one, which keeps the lane free of
    /// any per-observer bookkeeping and means a slow observer coalesces
    /// missed changes instead of queueing them.
    changes: watch::Sender<u64>,
}

impl SharedLane {
    /// A poisoned admission lock is recoverable: the guarded state is a queue
    /// and a counter, and every panic path that could poison it leaves both
    /// structurally intact. Refusing to admit transfers for the rest of the
    /// process lifetime would be the worse failure.
    fn lock(&self) -> MutexGuard<'_, LaneInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Signal that queue shape changed. Called after the admission lock is
    /// released so a watcher never wakes into contention with the mutation
    /// that woke it.
    fn announce_change(&self) {
        self.changes.send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    /// Rank of `id` among `tenant`'s own waiting jobs, 1-based. `None` once the
    /// job is active or finished. Sibling tenants are not counted, so a caller
    /// cannot infer that any other tenant is transferring.
    fn tenant_position(&self, tenant: TenantId, id: u64) -> Option<usize> {
        let inner = self.lock();
        let mut rank = 0;
        for job in &inner.queue {
            if job.tenant != tenant {
                continue;
            }
            rank += 1;
            if job.id == id {
                return Some(rank);
            }
        }
        None
    }

    /// Cancel by id wherever the job currently is. Removing a queued job frees
    /// its waiting slot immediately, which is what lets a client that gave up
    /// return capacity instead of holding it until a worker reaches it.
    fn cancel(&self, id: u64, reason: u8) -> ClientCancelResult {
        let mut inner = self.lock();
        let removed = inner
            .queue
            .iter()
            .position(|job| job.id == id)
            .and_then(|pos| inner.queue.remove(pos));
        let state = removed.as_ref().map(|job| &job.cancel).or_else(|| {
            inner
                .active
                .iter()
                .find(|job| job.id == id)
                .map(|job| &job.cancel)
        });
        let result = match state {
            Some(state) => {
                end_job(state, reason);
                match state.load(Ordering::SeqCst) {
                    CLIENT_CANCELLED => ClientCancelResult::Requested,
                    FINALIZING => ClientCancelResult::NotCancellable,
                    _ => ClientCancelResult::NotFound,
                }
            }
            None => ClientCancelResult::NotFound,
        };
        drop(inner);
        if let Some(job) = removed {
            // Delivery and captured destructors may call back into this lane.
            let _ = catch_unwind(AssertUnwindSafe(|| {
                if let Finished::Release(deliver) = (job.work)(WorkDispatch::Abort) {
                    deliver();
                }
            }));
        }
        self.wake.notify_all();
        self.announce_change();
        result
    }

    fn withdraw_queued(&self, id: u64) -> bool {
        let removed = {
            let mut inner = self.lock();
            inner
                .queue
                .iter()
                .position(|job| job.id == id)
                .and_then(|pos| inner.queue.remove(pos))
        };
        let Some(job) = removed else { return false };
        end_job(&job.cancel, CANCELLED);
        drop(job);
        self.announce_change();
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClientCancelResult {
    Requested,
    NotFound,
    NotCancellable,
}

/// Cancellation authority for one admission, separate from its queue observer.
#[derive(Clone)]
pub(crate) struct BulkClientCancel {
    shared: Arc<SharedLane>,
    id: u64,
    state: Arc<AtomicU8>,
}

impl BulkClientCancel {
    pub(crate) fn cancel(&self) -> ClientCancelResult {
        let result = self.shared.cancel(self.id, CLIENT_CANCELLED);
        // The worker may have released its slot before delivering the result.
        match self.state.load(Ordering::SeqCst) {
            FINALIZING => ClientCancelResult::NotCancellable,
            CLIENT_CANCELLED => ClientCancelResult::Requested,
            _ => result,
        }
    }
}

/// A tenant's admission handle. Cloning it is cheap and non-owning with
/// respect to lane lifetime: dropping every clone does not stop the process
/// lane, and holding one does not keep it alive.
#[derive(Clone)]
pub struct BulkTransferTenant {
    shared: Arc<SharedLane>,
    tenant: TenantId,
    stall_timeout: Duration,
}

impl BulkTransferTenant {
    pub(crate) fn with_stall_timeout(mut self, timeout: Duration) -> Self {
        self.stall_timeout = timeout;
        self
    }

    /// This tenant's no-progress bound, for the words that report a stall.
    pub(crate) fn stall_timeout(&self) -> Duration {
        self.stall_timeout
    }

    /// A cancellation signal carrying this tenant's stall bound for work
    /// outside lane admission: blocking-pool channel streams and async
    /// multipart metadata reads share the lane's no-progress policy. A
    /// [`StreamBridge`](crate::stream_bridge::StreamBridge) learns its bound
    /// only this way, so no bridge can hold a bound of its own.
    pub(crate) fn stall_signal(&self) -> BulkCancel {
        BulkCancel(Arc::new(AtomicU8::new(RUNNING)), self.stall_timeout)
    }

    /// Submit bulk work. One call consumes one admission whether or not the
    /// job runs, so a refusal happens before any large body is read.
    pub fn submit<T, F>(&self, job: F) -> Result<BulkJob<T>, BulkFull>
    where
        F: FnOnce(&BulkCancel) -> T + Send + 'static,
        T: Send + 'static,
    {
        let cancel = Arc::new(AtomicU8::new(RUNNING));
        let (tx, rx) = oneshot::channel();
        let state = cancel.clone();
        let work: WorkFn = Box::new(move |dispatch| {
            let value = match dispatch {
                WorkDispatch::Run(signal) => Some(job(signal)),
                WorkDispatch::Abort => None,
            };
            Finished::Release(Box::new(move || {
                let _ = tx.send(outcome_of(&state, value));
            }))
        });
        self.admit(cancel, rx, work)
    }

    /// Submit bulk work in phases that share one admission. `stage` runs on
    /// a worker like any job. When it answers [`Staging::Park`], the worker
    /// goes back to the lane while the job keeps its slot, and the caller
    /// receives a [`ParkedBulkJob`] holding what was staged: it can wait for
    /// something no thread should be held for, then resume the job on a
    /// worker with work that ends it or parks it again
    /// ([`resume_parking`](ParkedBulkJob::resume_parking)).
    /// The slot is released when the job ends, or when what was staged has
    /// been removed after a parked job was dropped, so the number of staged
    /// bodies never exceeds the number of slots.
    pub(crate) fn submit_parking<S, T, F>(
        &self,
        stage: F,
    ) -> Result<BulkJob<Staged<S, T>>, BulkFull>
    where
        F: FnOnce(&BulkCancel) -> Staging<S, T> + Send + 'static,
        S: Send + 'static,
        T: Send + 'static,
    {
        let cancel = Arc::new(AtomicU8::new(RUNNING));
        let (tx, rx) = oneshot::channel();
        let state = cancel.clone();
        let work: WorkFn = Box::new(move |dispatch| {
            let staging = match dispatch {
                WorkDispatch::Run(signal) => Some(stage(signal)),
                WorkDispatch::Abort => None,
            };
            let value = match staging {
                Some(Staging::Park(staged)) => return deliver_parked(state, tx, staged),
                Some(Staging::Done(value)) => Some(Staged::Done(value)),
                None => None,
            };
            Finished::Release(Box::new(move || {
                let _ = tx.send(outcome_of(&state, value));
            }))
        });
        self.admit(cancel, rx, work)
    }

    /// One call consumes one admission whether or not the job runs, so a
    /// refusal happens before any large body is read.
    fn admit<T>(
        &self,
        cancel: Arc<AtomicU8>,
        rx: oneshot::Receiver<BulkOutcome<T>>,
        work: WorkFn,
    ) -> Result<BulkJob<T>, BulkFull> {
        let mut inner = self.shared.lock();
        // A shutting-down lane has already drained its queue, so accepting
        // here would park the caller on a result no worker will ever deliver.
        // Refusing with the same retry shape is truthful: the transfer did not
        // run and retrying against the next process is the correct action.
        if inner.shutdown
            || inner.active.len() + inner.queue.len() >= ACTIVE_CAPACITY + WAITING_CAPACITY
        {
            METRIC_REFUSED.increment();
            return Err(BulkFull);
        }

        let id = inner.next_id;
        inner.next_id += 1;

        inner.queue.push_back(QueuedJob {
            metrics: JobMetrics {
                cancel: cancel.clone(),
                queued: Some(METRIC_QUEUED.enter()),
                running: None,
                panicked: false,
            },
            id,
            tenant: self.tenant,
            cancel: cancel.clone(),
            stall_timeout: self.stall_timeout,
            work,
        });
        drop(inner);
        self.shared.wake.notify_all();
        self.shared.announce_change();

        Ok(BulkJob {
            id,
            tenant: self.tenant,
            shared: self.shared.clone(),
            cancel,
            rx: Some(rx),
        })
    }
}

/// What a job reports once its work has returned. A job that ended during
/// the work reports why it ended, not its value: a job that returned early
/// holds a partial value its caller must not mistake for a completed
/// transfer.
fn outcome_of<T>(state: &AtomicU8, value: Option<T>) -> BulkOutcome<T> {
    match state.load(Ordering::SeqCst) {
        RUNNING | FINALIZING => match value {
            Some(value) => BulkOutcome::Done(value),
            None => BulkOutcome::Cancelled,
        },
        CLIENT_CANCELLED => BulkOutcome::ClientCancelled,
        STALLED => BulkOutcome::Stalled,
        _ => BulkOutcome::Cancelled,
    }
}

/// What a phase that answered [`Staging::Park`] hands its worker: the slot
/// stays taken, and the delivery carries `staged` to the caller through
/// `tx` as a [`ParkedBulkJob`] on it. A job that ended while the phase ran
/// delivers why, and the parked value dropped with the unsent outcome
/// removes what was staged on the slot it still holds.
fn deliver_parked<S, T>(
    state: Arc<AtomicU8>,
    tx: oneshot::Sender<BulkOutcome<Staged<S, T>>>,
    staged: S,
) -> Finished
where
    S: Send + 'static,
    T: Send + 'static,
{
    Finished::Park(Box::new(move |slot| {
        let parked = ParkedBulkJob {
            slot: Some(slot),
            staged: Some(staged),
        };
        Box::new(move || {
            let _ = tx.send(outcome_of(&state, Some(Staged::Parked(parked))));
        })
    }))
}

/// What a phase of a [`submit_parking`](BulkTransferTenant::submit_parking)
/// job answers: its first, or one resumed by
/// [`resume_parking`](ParkedBulkJob::resume_parking).
pub(crate) enum Staging<S, T> {
    /// Keep the slot and hand `S` to the caller to resume with.
    Park(S),
    /// The job is over with this value; nothing was left staged.
    Done(T),
}

/// What the caller of a parking job receives from a phase that may park.
pub(crate) enum Staged<S: Send + 'static, T> {
    Parked(ParkedBulkJob<S>),
    Done(T),
}

/// The slot of a job that left its worker between two phases. Whoever holds
/// it holds one unit of the lane's active capacity.
struct HeldSlot {
    shared: Arc<SharedLane>,
    id: u64,
    state: Arc<AtomicU8>,
    stall_timeout: Duration,
    metrics: JobMetrics,
}

impl HeldSlot {
    /// Send `work` to a worker on this slot. A lane that has shut down has
    /// no worker left: the slot's record is released here and `work` is
    /// given back for the caller to drop where it stands.
    fn run(self, work: ResumedWork) -> Result<(), ResumedWork> {
        let Self {
            shared,
            id,
            state,
            stall_timeout,
            metrics,
        } = self;
        let mut inner = shared.lock();
        if inner.shutdown {
            inner.active.retain(|active| active.id != id);
            drop(inner);
            drop(metrics);
            shared.announce_change();
            return Err(work);
        }
        inner.resumed.push_back(ResumedJob {
            metrics,
            id,
            state,
            stall_timeout,
            work,
        });
        drop(inner);
        shared.wake.notify_all();
        Ok(())
    }
}

/// A job parked between two of its phases, holding its slot and the value
/// the phase before staged. The job stays cancellable: a client's cancel, a
/// drop of this value and the lane's shutdown each end it, and what was
/// staged is then removed before the slot is free. A job may park more than
/// once ([`resume_parking`](Self::resume_parking)), each time as at its
/// first park.
pub(crate) struct ParkedBulkJob<S: Send + 'static> {
    slot: Option<HeldSlot>,
    staged: Option<S>,
}

impl<S: Send + 'static> ParkedBulkJob<S> {
    /// What the first phase staged, for the caller to read while it waits.
    pub(crate) fn staged(&self) -> &S {
        self.staged
            .as_ref()
            .expect("an unresumed job holds its value")
    }

    /// Resolves once the job has been cancelled or its lane has shut down. A
    /// caller waiting for something else while the job is parked selects on
    /// this, so a job that ended does not keep its slot and its staged value
    /// for as long as that wait takes.
    pub(crate) async fn cancelled(&self) {
        let slot = self.slot.as_ref().expect("an unresumed job holds its slot");
        // Subscribed before the first look, so a change between the look and
        // the wait is not missed.
        let mut changes = slot.shared.changes.subscribe();
        loop {
            if slot.state.load(Ordering::SeqCst) != RUNNING || slot.shared.lock().shutdown {
                return;
            }
            if changes.changed().await.is_err() {
                return;
            }
        }
    }

    /// End the parked job and say why it ended, as its outcome would have:
    /// for the caller whose [`cancelled`](Self::cancelled) wait resolved.
    /// What was staged is removed as for any drop of a parked job.
    pub(crate) fn abandon<T>(self) -> BulkOutcome<T> {
        let state = self
            .slot
            .as_ref()
            .expect("an unresumed job holds its slot")
            .state
            .clone();
        drop(self);
        outcome_of(&state, None)
    }

    /// Run `work` with the staged value on a lane worker, on the slot this
    /// job has held since it was admitted. `work` gets the job's own
    /// cancellation signal and decides, with
    /// [`begin_finalization`](BulkCancel::begin_finalization), whether a
    /// cancel that arrived first wins. It answers [`Staging::Park`] to keep
    /// the slot and hand its caller a new parked job holding what it
    /// staged, as a first phase that parks does, or [`Staging::Done`] to
    /// end the job with its value. The work must not
    /// claim finalization before it parks again: a parked job that claimed
    /// is cancelled by nothing, so its wait on [`cancelled`](Self::cancelled)
    /// would end at once and its [`claim`](Self::claim) would lose. A job
    /// that ended while the work ran (a client's cancel, its
    /// [`ResumedBulkJob`] dropped, its stall bound, the lane's shutdown)
    /// delivers why, and what the work parked is removed on a worker, on
    /// the slot the job still holds, before the slot is free. A lane that
    /// has shut down runs nothing: the staged value is dropped here and the
    /// outcome is `Cancelled`.
    pub(crate) fn resume_parking<S2, T, F>(self, work: F) -> ResumedBulkJob<Staged<S2, T>>
    where
        F: FnOnce(S, &BulkCancel) -> Staging<S2, T> + Send + 'static,
        S2: Send + 'static,
        T: Send + 'static,
    {
        self.resume_on_slot(move |staged, signal, tx| {
            let state = Arc::clone(&signal.0);
            match work(staged, signal) {
                Staging::Park(again) => deliver_parked(state, tx, again),
                Staging::Done(value) => Finished::Release(Box::new(move || {
                    let _ = tx.send(outcome_of(&state, Some(Staged::Done(value))));
                })),
            }
        })
    }

    /// Send `work` to a lane worker on the slot this job holds, with the
    /// staged value, the job's own cancellation signal and the sender of
    /// the job's next outcome: it answers what the worker does with the
    /// slot. On a lane that has shut down the work, the staged value in it
    /// and the sender drop here, which the receiver reads as `Cancelled`.
    fn resume_on_slot<T, F>(mut self, work: F) -> ResumedBulkJob<T>
    where
        F: FnOnce(S, &BulkCancel, oneshot::Sender<BulkOutcome<T>>) -> Finished + Send + 'static,
        T: Send + 'static,
    {
        let slot = self.slot.take().expect("an unresumed job holds its slot");
        let staged = self
            .staged
            .take()
            .expect("an unresumed job holds its value");
        let (tx, rx) = oneshot::channel();
        let state = slot.state.clone();
        let signal = BulkCancel(slot.state.clone(), slot.stall_timeout);
        let resumed: ResumedWork = Box::new(move || work(staged, &signal, tx));
        drop(slot.run(resumed));
        ResumedBulkJob {
            rx: Some(rx),
            state,
        }
    }

    /// Claim finalization on the calling thread, which waits for nothing:
    /// the one transition
    /// [`begin_finalization`](BulkCancel::begin_finalization) makes, on the
    /// job's own state. For a phase that waits for what no lane worker may
    /// be held for, and so cannot run as resumed work on a worker
    /// ([`resume_parking`](Self::resume_parking)). A
    /// cancel, a stall or a shutdown that ended
    /// the job first keeps it ended: the job is abandoned as
    /// [`abandon`](Self::abandon) abandons it, and `Err` says why it ended.
    /// Won, the caller owns the slot and the staged value
    /// ([`ClaimedBulkJob`]), and no cancel, dropped handle or shutdown
    /// changes the job from then on.
    pub(crate) fn claim<T>(mut self) -> Result<ClaimedBulkJob<S>, BulkOutcome<T>> {
        let state = &self
            .slot
            .as_ref()
            .expect("an unresumed job holds its slot")
            .state;
        if !end_job(state, FINALIZING) {
            return Err(self.abandon());
        }
        Ok(ClaimedBulkJob {
            slot: self.slot.take(),
            staged: self.staged.take(),
        })
    }
}

/// A parked job that claimed finalization ([`ParkedBulkJob::claim`]): its
/// slot and the value its last phase staged, for an owner that ends the
/// job off the lane. Nothing cancels it. The slot stays taken until this is
/// dropped, however its owner ends (an answer, a refusal, an unwind): the
/// drop sends what is left of the staged value to a lane worker, which
/// drops it there and only then releases the slot, so a job admitted
/// meanwhile never stages beside a body that is not gone. The job is
/// counted as finished.
pub(crate) struct ClaimedBulkJob<S: Send + 'static> {
    slot: Option<HeldSlot>,
    staged: Option<S>,
}

impl<S: Send + 'static> ClaimedBulkJob<S> {
    /// Take the staged value out, for the owner to publish or to work on;
    /// none once it was taken.
    pub(crate) fn take_staged(&mut self) -> Option<S> {
        self.staged.take()
    }

    /// Give back the staged value taken out, or what is left of it, for
    /// this job's drop to remove on a lane worker.
    pub(crate) fn put_back(&mut self, staged: S) {
        self.staged = Some(staged);
    }
}

impl<S: Send + 'static> Drop for ClaimedBulkJob<S> {
    fn drop(&mut self) {
        let Some(slot) = self.slot.take() else {
            return;
        };
        let left = self.staged.take();
        // What is left of the staged value is removed on a worker, on the
        // slot the job still holds, and the worker releases the slot only
        // once that work has returned. After a shutdown there is no worker:
        // the slot's record goes, and the value is dropped right here.
        let removal: ResumedWork = Box::new(move || {
            drop(left);
            Finished::Release(Box::new(|| {}))
        });
        drop(slot.run(removal));
    }
}

impl<S: Send + 'static> Drop for ParkedBulkJob<S> {
    fn drop(&mut self) {
        let (Some(slot), Some(staged)) = (self.slot.take(), self.staged.take()) else {
            return;
        };
        end_job(&slot.state, CANCELLED);
        // The staged value is removed on a worker, on the slot the job still
        // holds, and the slot is released only after that: otherwise newly
        // admitted jobs could stage before this one's body is gone. After a
        // shutdown there is no worker, and the value is dropped right here.
        let discard: ResumedWork = Box::new(move || {
            drop(staged);
            Finished::Release(Box::new(|| {}))
        });
        drop(slot.run(discard));
    }
}

/// A resumed phase of a parked job, running or waiting for a worker.
/// Dropping it before its outcome is received ends a job that has not yet
/// claimed finalization, as dropping a [`BulkJob`] does: the caller is gone,
/// and the resumed work then removes what was staged instead of publishing
/// it for nobody, and what work that parks again parked is removed on a
/// worker before the slot frees. Work that has claimed runs to its end on
/// the worker.
pub(crate) struct ResumedBulkJob<T> {
    rx: Option<oneshot::Receiver<BulkOutcome<T>>>,
    state: Arc<AtomicU8>,
}

impl<T> ResumedBulkJob<T> {
    /// Await the outcome: the work's value, or a job parked again. A
    /// dropped sender means the lane had shut down and ran nothing, which is
    /// reported as `Cancelled`.
    pub(crate) async fn outcome(mut self) -> BulkOutcome<T> {
        let outcome = match self.rx.as_mut() {
            Some(rx) => rx.await.unwrap_or(BulkOutcome::Cancelled),
            None => BulkOutcome::Cancelled,
        };
        self.rx = None;
        outcome
    }
}

impl<T> Drop for ResumedBulkJob<T> {
    fn drop(&mut self) {
        // Cancellation only changes RUNNING, so finalizing work keeps its
        // result.
        if self.rx.is_some() {
            end_job(&self.state, CANCELLED);
        }
    }
}

/// A submitted job's handle. Dropping it before its outcome is received
/// cancels the job, which is what makes a dropped request or an abandoned
/// response release admission rather than holding a worker until the
/// transfer finishes for nobody. Once the outcome is received the job is
/// over, or it parked and the `ParkedBulkJob` in the outcome is what
/// cancels it.
pub struct BulkJob<T> {
    id: u64,
    tenant: TenantId,
    shared: Arc<SharedLane>,
    cancel: Arc<AtomicU8>,
    rx: Option<oneshot::Receiver<BulkOutcome<T>>>,
}

impl<T> BulkJob<T> {
    /// Rank among this tenant's waiting jobs, 1-based; `None` once running.
    pub fn position(&self) -> Option<usize> {
        self.shared.tenant_position(self.tenant, self.id)
    }

    /// A non-owning view of this job's queue state, for an observer that
    /// reports progress. Deliberately separate from the job handle: the handle
    /// cancels on drop, so an observer holding one would keep a transfer alive
    /// exactly as long as the observer lived.
    pub fn tracker(&self) -> BulkTracker {
        BulkTracker {
            id: self.id,
            tenant: self.tenant,
            shared: self.shared.clone(),
        }
    }

    /// Cancel without waiting for the outcome.
    pub fn cancel(&self) {
        self.shared.cancel(self.id, CANCELLED);
    }

    pub(crate) fn client_cancel(&self) -> BulkClientCancel {
        BulkClientCancel {
            shared: self.shared.clone(),
            id: self.id,
            state: self.cancel.clone(),
        }
    }

    pub(crate) fn withdraw_queued(&self) -> bool {
        self.shared.withdraw_queued(self.id)
    }

    /// Borrow the receiver so dropping a pending wait does not lose delivery.
    pub(crate) async fn settled(&mut self) -> BulkOutcome<T> {
        let outcome = match self.rx.as_mut() {
            Some(rx) => rx.await.unwrap_or(BulkOutcome::Cancelled),
            None => BulkOutcome::Cancelled,
        };
        self.rx = None;
        outcome
    }

    /// Await the outcome. A dropped sender means the job was drained at
    /// shutdown or unwound, both of which are reported as `Cancelled`.
    pub async fn outcome(mut self) -> BulkOutcome<T> {
        self.settled().await
    }

    /// Blocking form of [`BulkJob::outcome`], for callers that are not on an
    /// async runtime.
    pub fn wait(mut self) -> BulkOutcome<T> {
        match self.rx.take() {
            Some(rx) => rx.blocking_recv().unwrap_or(BulkOutcome::Cancelled),
            None => BulkOutcome::Cancelled,
        }
    }
}

impl<T> Drop for BulkJob<T> {
    fn drop(&mut self) {
        // A received outcome ends this handle's say over the job: a finished
        // job is in neither collection, and a parked one must not be
        // cancelled by the handle its outcome came through.
        // Finalizing work keeps its result: cancellation only changes RUNNING.
        if self.rx.is_some() {
            self.shared.cancel(self.id, CANCELLED);
        }
    }
}

/// Where a tracked job currently sits, as an observer sees it.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum BulkState {
    /// Queued, with a 1-based rank among this tenant's own waiting jobs.
    Waiting(usize),
    /// Running, or finished. An observer cannot distinguish those and does not
    /// need to: the HTTP response is what reports the outcome.
    Active,
}

/// Non-owning observer of one job's queue state. Dropping it does nothing to
/// the job, which is the whole point of it being separate from `BulkJob`.
pub struct BulkTracker {
    id: u64,
    tenant: TenantId,
    shared: Arc<SharedLane>,
}

impl BulkTracker {
    pub fn state(&self) -> BulkState {
        match self.shared.tenant_position(self.tenant, self.id) {
            Some(rank) => BulkState::Waiting(rank),
            None => BulkState::Active,
        }
    }

    /// Resolves when queue shape changes. A watcher that falls behind
    /// coalesces the missed changes into one wake, so a burst of promotions
    /// cannot make an observer emit a frame per promotion.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.shared.changes.subscribe()
    }
}

/// The process-owned lane: the lifecycle object and the sole owner of the
/// worker threads. Exactly one exists per hosted process and per standalone
/// serve. Dropping the last owner shuts the lane down.
pub struct BulkTransferLane {
    shared: Arc<SharedLane>,
    workers: Vec<JoinHandle<()>>,
    next_tenant: Mutex<u64>,
}

impl BulkTransferLane {
    /// Allocate the lane and start its workers.
    pub fn new() -> Arc<Self> {
        let shared = Arc::new(SharedLane {
            inner: Mutex::new(LaneInner {
                queue: VecDeque::new(),
                active: Vec::new(),
                resumed: VecDeque::new(),
                shutdown: false,
                next_id: 1,
            }),
            wake: Condvar::new(),
            changes: watch::channel(0).0,
        });

        let mut workers = Vec::with_capacity(ACTIVE_CAPACITY);
        for index in 0..ACTIVE_CAPACITY {
            let worker_shared = shared.clone();
            let handle = std::thread::Builder::new()
                .name(format!("chan-bulk-transfer-{index}"))
                .spawn(move || worker_main(worker_shared))
                .expect("spawn bulk transfer worker");
            workers.push(handle);
        }

        Arc::new(Self {
            shared,
            workers,
            next_tenant: Mutex::new(1),
        })
    }

    /// Mint one tenant handle over this lane. Distinct tenants share the
    /// global FIFO but see only their own positions.
    pub fn tenant(&self) -> BulkTransferTenant {
        let mut next = self.next_tenant.lock().unwrap_or_else(|e| e.into_inner());
        let tenant = TenantId(*next);
        *next += 1;
        BulkTransferTenant {
            shared: self.shared.clone(),
            tenant,
            stall_timeout: crate::config::TransferConfig::default().stall_timeout(),
        }
    }
}

impl Drop for BulkTransferLane {
    fn drop(&mut self) {
        {
            let mut inner = self.shared.lock();
            inner.shutdown = true;
            for job in &inner.active {
                end_job(&job.cancel, CANCELLED);
            }
            // Dropping the queued work drops each job's result sender, so a
            // waiting caller observes Cancelled instead of hanging on a
            // transfer that will never start.
            inner.queue.clear();
        }
        self.shared.wake.notify_all();
        self.shared.announce_change();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

enum NextWork {
    Queued(QueuedJob),
    Resumed(ResumedJob),
}

fn worker_main(shared: Arc<SharedLane>) {
    loop {
        let next = {
            let mut inner = shared.lock();
            loop {
                // Before the shutdown check: resumed work owns a staged
                // value that only a worker removes or publishes, and none
                // is added once shutdown is set.
                if let Some(resumed) = inner.resumed.pop_front() {
                    break NextWork::Resumed(resumed);
                }
                if inner.shutdown {
                    return;
                }
                if inner.active.len() < ACTIVE_CAPACITY {
                    if let Some(job) = inner.queue.pop_front() {
                        inner.active.push(ActiveJob {
                            id: job.id,
                            cancel: job.cancel.clone(),
                        });
                        break NextWork::Queued(job);
                    }
                }
                inner = shared.wake.wait(inner).unwrap_or_else(|e| e.into_inner());
            }
        };

        let (id, state, stall_timeout, mut metrics, finished) = match next {
            NextWork::Queued(job) => {
                shared.announce_change();
                let QueuedJob {
                    mut metrics,
                    id,
                    cancel,
                    stall_timeout,
                    work,
                    ..
                } = job;
                metrics.start();
                let signal = BulkCancel(cancel.clone(), stall_timeout);
                // First boundary: a panicking transfer must not take the
                // worker with it, or one bad job would permanently halve the
                // lane.
                let finished =
                    catch_unwind(AssertUnwindSafe(move || work(WorkDispatch::Run(&signal))));
                (id, cancel, stall_timeout, metrics, finished)
            }
            NextWork::Resumed(resumed) => {
                let ResumedJob {
                    metrics,
                    id,
                    state,
                    stall_timeout,
                    work,
                } = resumed;
                let finished = catch_unwind(AssertUnwindSafe(work));
                (id, state, stall_timeout, metrics, finished)
            }
        };
        let finished = match finished {
            Ok(Finished::Park(park)) => {
                // The slot goes with the parked job instead of being
                // released, whether its first phase parked it or resumed
                // work parked it again; only the delivery is left to run.
                let deliver = park(HeldSlot {
                    shared: shared.clone(),
                    id,
                    state,
                    stall_timeout,
                    metrics,
                });
                let _ = catch_unwind(AssertUnwindSafe(deliver));
                continue;
            }
            Ok(Finished::Release(deliver)) => Ok(deliver),
            Err(panic) => Err(panic),
        };
        metrics.panicked = finished.is_err();

        // Release the slot and wake a waiting worker BEFORE delivering, so a
        // slow or panicking delivery cannot hold capacity that queued work is
        // waiting on.
        {
            let mut inner = shared.lock();
            inner.active.retain(|active| active.id != id);
        }
        shared.wake.notify_all();
        shared.announce_change();

        // Second boundary: delivery drops the result value when the receiver
        // is gone, and a user value with a panicking destructor would
        // otherwise unwind on the worker after its slot was already released.
        if let Ok(deliver) = finished {
            let _ = catch_unwind(AssertUnwindSafe(deliver));
        }
    }
}

#[cfg(test)]
#[path = "bulk_transfer_cancellation_tests.rs"]
mod cancellation_tests;

#[cfg(test)]
pub(crate) mod test_support {
    //! Standalone cancellation signals, so a route's writer or reader can be
    //! unit-tested at its own seam without admitting a job to reach one.

    use super::*;

    pub(crate) fn uncancelled() -> BulkCancel {
        BulkCancel(Arc::new(AtomicU8::new(RUNNING)), Duration::from_secs(300))
    }

    pub(crate) fn with_stall_timeout(timeout: Duration) -> BulkCancel {
        BulkCancel(Arc::new(AtomicU8::new(RUNNING)), timeout)
    }

    pub(crate) fn cancelled() -> BulkCancel {
        BulkCancel(Arc::new(AtomicU8::new(CANCELLED)), Duration::from_secs(300))
    }

    /// A signal a test can flip while a writer or reader is mid-stream.
    ///
    /// `uncancelled` and `cancelled` are fixed at construction, so neither can
    /// tell a per-chunk check apart from a single check before the loop: the
    /// first never fires and the second is already set when the work starts.
    /// The cadence is the half whose violation leaks a slot, so proving it
    /// needs a flag that changes after the work is underway.
    pub(crate) fn cancel_switch() -> (BulkCancel, CancelSwitch) {
        let state = Arc::new(AtomicU8::new(RUNNING));
        (
            BulkCancel(state.clone(), Duration::from_secs(300)),
            CancelSwitch(state),
        )
    }

    /// The test's end of a [`cancel_switch`] signal.
    pub(crate) struct CancelSwitch(Arc<AtomicU8>);

    impl CancelSwitch {
        pub(crate) fn cancel(&self) {
            end_job(&self.0, CANCELLED);
        }
    }

    /// A tenant on its OWN lane. Tests that saturate admission must not use
    /// the shared test lane: filling it would refuse admission for every other
    /// test running at the same time. The returned lane must stay in scope for
    /// the test's life; dropping it shuts the workers down.
    pub(crate) fn isolated_tenant() -> (Arc<BulkTransferLane>, BulkTransferTenant) {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        (lane, tenant)
    }

    /// The lane's queue-shape changes as `tenant` sees them, for a test that
    /// acts once one of its jobs is admitted or promoted. A test that needs
    /// a particular state checks it after each coalesced notification.
    pub(crate) fn lane_changes(tenant: &BulkTransferTenant) -> watch::Receiver<u64> {
        tenant.shared.changes.subscribe()
    }

    /// Jobs running on `tenant`'s lane, every tenant's counted.
    pub(crate) fn active_jobs(tenant: &BulkTransferTenant) -> usize {
        tenant.shared.lock().active.len()
    }

    pub(crate) fn lane_counts(tenant: &BulkTransferTenant) -> (usize, usize) {
        let inner = tenant.shared.lock();
        (inner.active.len(), inner.queue.len())
    }

    /// Jobs on `tenant`'s lane that claimed finalization and still hold
    /// their slot.
    pub(crate) fn finalizing_jobs(tenant: &BulkTransferTenant) -> usize {
        let inner = tenant.shared.lock();
        inner
            .active
            .iter()
            .filter(|job| job.cancel.load(Ordering::SeqCst) == FINALIZING)
            .count()
    }

    /// The lane total each watched job was counted in when it ended, keyed
    /// by the address of the job's state. The process-wide totals cannot
    /// say which job they counted while other tests run; the address is
    /// not reused while the watching test holds the job's state.
    static COUNTED: Mutex<Vec<(usize, Option<&'static chan_metrics::Total>)>> =
        Mutex::new(Vec::new());

    /// Watch `job`: once its metrics count it, [`counted_in`] answers the
    /// total they counted it in.
    pub(super) fn watch_counted(job: &BulkClientCancel) {
        let key = Arc::as_ptr(&job.state) as usize;
        COUNTED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((key, None));
    }

    /// The total a watched job was counted in, or `None` before it was
    /// counted; ends the watch.
    pub(super) fn counted_in(job: &BulkClientCancel) -> Option<&'static chan_metrics::Total> {
        let key = Arc::as_ptr(&job.state) as usize;
        let mut counted = COUNTED.lock().unwrap_or_else(|e| e.into_inner());
        let at = counted.iter().position(|(watched, _)| *watched == key)?;
        counted.swap_remove(at).1
    }

    /// Called as a job's metrics count it: records the total for a watched
    /// job.
    pub(super) fn record_counted(state: &Arc<AtomicU8>, total: &'static chan_metrics::Total) {
        let key = Arc::as_ptr(state) as usize;
        let mut counted = COUNTED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = counted.iter_mut().find(|(watched, _)| *watched == key) {
            entry.1 = Some(total);
        }
    }

    /// Bounds a missing release or body completion, not admission or setup.
    /// The response stays unpolled until its private lane is empty, so a
    /// producer that waits for its reader cannot end this wait itself.
    pub(crate) const DOWNLOAD_HANG_GUARD: Duration = Duration::from_secs(60);

    /// Hold a response unpolled until its job releases the private lane.
    pub(crate) async fn assert_stalled_download_releases_slot(
        tenant: &BulkTransferTenant,
        response: axum::response::Response,
    ) {
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        // Subscribe before reading the count so a release between the read
        // and the wait is retained. An already released job is valid too:
        // filling the lane here would race the download's stall timer.
        let mut changes = lane_changes(tenant);
        let released = tokio::time::timeout(DOWNLOAD_HANG_GUARD, async {
            while lane_counts(tenant) != (0, 0) {
                changes.changed().await.expect("the private lane is alive");
            }
        })
        .await;
        // Dropping the response unblocks a sender that missed its stall bound
        // before the lane's owner joins that worker during unwinding.
        if released.is_err() {
            drop(response);
            panic!("unpolled download kept its lane slot past the stall bound");
        }
        let body = tokio::time::timeout(
            DOWNLOAD_HANG_GUARD,
            axum::body::to_bytes(response.into_body(), usize::MAX),
        )
        .await
        .unwrap();
        assert!(body.is_err(), "an aborted download must fail its body");
    }

    /// A file part that supplies bytes and then leaves its body open forever.
    pub(crate) async fn stalled_multipart() -> axum::extract::Multipart {
        use axum::extract::FromRequest;
        use futures::StreamExt;

        let prefix = format!(
            "--stall-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"stalled.bin\"\r\n\r\n{}",
            "x".repeat(4096),
        );
        let stream = futures::stream::once(async move {
            Ok::<_, std::io::Error>(axum::body::Bytes::from(prefix))
        })
        .chain(futures::stream::pending());
        let request = axum::http::Request::builder()
            .header(
                axum::http::header::CONTENT_TYPE,
                "multipart/form-data; boundary=stall-boundary",
            )
            .body(axum::body::Body::from_stream(stream))
            .unwrap();
        axum::extract::Multipart::from_request(request, &())
            .await
            .unwrap()
    }

    /// Hold every admission slot on `tenant`'s lane. Dropping the returned
    /// senders releases the held jobs.
    pub(crate) fn saturate_admission(
        tenant: &BulkTransferTenant,
    ) -> (Vec<std::sync::mpsc::Sender<()>>, Vec<BulkJob<()>>) {
        let mut releases = Vec::new();
        let mut held = Vec::new();
        for _ in 0..(ACTIVE_CAPACITY + WAITING_CAPACITY) {
            let (release, park) = std::sync::mpsc::channel::<()>();
            releases.push(release);
            held.push(
                tenant
                    .submit(move |_| {
                        let _ = park.recv();
                    })
                    .expect("within the process budget"),
            );
        }
        (releases, held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A bridge holds no bound of its own: a signal minted from a tenant
    /// carries the bound that tenant captured from the server config, so a
    /// `[transfer].stall_timeout_secs` edit reaches the text, report and
    /// graph streams exactly as it reaches bulk sends.
    #[test]
    fn a_stall_signal_carries_its_tenant_bound() {
        let lane = BulkTransferLane::new();
        let configured = lane.tenant().with_stall_timeout(Duration::from_secs(42));
        assert_eq!(configured.stall_signal().1, Duration::from_secs(42));
        assert_eq!(
            lane.tenant().stall_signal().1,
            crate::config::TransferConfig::default().stall_timeout()
        );
    }

    #[test]
    fn a_stall_signal_distinguishes_silence_from_cancellation() {
        let signal = test_support::with_stall_timeout(Duration::from_millis(25));
        let (_silent, mut rx) = tokio::sync::mpsc::channel::<()>(1);
        assert!(!signal.is_stalled());
        assert_eq!(signal.stall_timeout(), Duration::from_millis(25));
        assert_eq!(
            signal.recv(&mut rx).unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
        assert!(signal.is_stalled());
        let cancelled = test_support::cancelled();
        assert!(cancelled.is_cancelled());
        assert!(!cancelled.is_stalled());
    }

    #[test]
    fn channel_wake_retains_notification_before_parking() {
        let wake = Arc::new(ChannelWake::default());
        wake.wake_by_ref();
        assert!(wake.wait(Duration::from_millis(25)));
        assert!(!wake.wait(Duration::ZERO), "the notification is consumed");
    }

    fn assert_runtime_drop_cancels_channel_wait<F: Future + Send + 'static, P>(future: F, peer: P) {
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let lane = BulkTransferLane::new();
                let tenant = lane.tenant().with_stall_timeout(Duration::from_secs(5));
                let (pending_tx, pending_rx) = mpsc::sync_channel(1);
                let job = tenant
                    .submit(move |cancel| {
                        let mut future = std::pin::pin!(future);
                        let mut pending_tx = Some(pending_tx);
                        cancel
                            .wait_for_progress(std::future::poll_fn(|context| {
                                let result = future.as_mut().poll(context);
                                if result.is_pending() {
                                    if let Some(tx) = pending_tx.take() {
                                        tx.send(()).unwrap();
                                    }
                                }
                                result
                            }))
                            .map(|_| ())
                    })
                    .unwrap();
                pending_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                // The worker has registered its channel waker. Drop now joins
                // it on the only runtime thread, where timers cannot advance.
                drop(lane);
                assert!(matches!(job.outcome().await, BulkOutcome::Cancelled));
            });
            drop(runtime);
            done_tx.send(()).unwrap();
        });
        let completed = done_rx.recv_timeout(Duration::from_secs(2));
        // Closing the peer wakes a faulty waiter before the failure is raised.
        drop(peer);
        if completed.is_err() {
            let _ = done_rx.recv_timeout(Duration::from_secs(2));
        }
        assert!(
            completed.is_ok(),
            "lane Drop must cancel the channel wait without a running timer driver"
        );
        thread.join().unwrap();
    }

    #[test]
    fn runtime_drop_cancels_a_full_download_channel_wait() {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(()).unwrap();
        assert_runtime_drop_cancels_channel_wait(async move { tx.reserve().await.map(|_| ()) }, rx);
    }

    #[test]
    fn runtime_drop_cancels_an_empty_upload_channel_wait() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(1);
        assert_runtime_drop_cancels_channel_wait(async move { rx.recv().await }, tx);
    }

    /// The item's central claim, in the only form that is decidable rather
    /// than a stopwatch reading: a fully saturated lane must leave the
    /// blocking pool entirely free, because that pool is where editor saves
    /// and terminal spawns run.
    ///
    /// The runtime is built with a blocking pool far smaller than the lane's
    /// admission capacity. If a single admitted job drew from that pool, 34
    /// parked jobs would exhaust two threads and the probe below could never
    /// run at all. So the assertion is completion versus deadlock rather than
    /// fast versus slow, and no timing threshold decides it.
    ///
    /// The first half is a fixture check, not decoration. It establishes that
    /// the pool limit is genuinely enforced, so the lane's non-participation
    /// in the second half is evidence rather than a coincidence: without it,
    /// a probe that completed while the lane was saturated would prove
    /// nothing, since it would also complete against an unbounded pool.
    #[test]
    fn a_saturated_lane_leaves_the_blocking_pool_free() {
        const POOL: usize = 2;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(POOL)
            .enable_all()
            .build()
            .expect("runtime");

        runtime.block_on(async {
            // Fixture: fill the pool itself and confirm a further blocking task
            // really is held off, then confirm it runs the moment a thread
            // frees. Both directions, so the bound is pinned at POOL rather
            // than assumed.
            let mut pool_releases = Vec::new();
            for _ in 0..POOL {
                let (release, park) = mpsc::channel::<()>();
                pool_releases.push(release);
                tokio::task::spawn_blocking(move || {
                    let _ = park.recv();
                });
            }
            let (probe_tx, mut probe_rx) = tokio::sync::mpsc::channel::<()>(1);
            let queued = probe_tx.clone();
            tokio::task::spawn_blocking(move || {
                let _ = queued.blocking_send(());
            });
            assert!(
                tokio::time::timeout(Duration::from_millis(200), probe_rx.recv())
                    .await
                    .is_err(),
                "the blocking pool must be full, or the second half proves nothing"
            );
            pool_releases.pop();
            assert!(
                tokio::time::timeout(Duration::from_secs(10), probe_rx.recv())
                    .await
                    .is_ok(),
                "freeing a pool thread must let the queued blocking task run"
            );
            drop(pool_releases);

            // The property: every admission slot held, and a blocking task
            // still runs. Under a lane that borrowed the ambient pool these 34
            // parked jobs would own every thread and this would never return.
            let (_lane, bulk) = test_support::isolated_tenant();
            let (releases, held) = test_support::saturate_admission(&bulk);
            assert!(
                bulk.submit(|_| {}).is_err(),
                "the lane must actually be saturated"
            );

            let (ran_tx, mut ran_rx) = tokio::sync::mpsc::channel::<()>(1);
            tokio::task::spawn_blocking(move || {
                let _ = ran_tx.blocking_send(());
            });
            assert!(
                tokio::time::timeout(Duration::from_secs(10), ran_rx.recv())
                    .await
                    .is_ok(),
                "a saturated transfer lane must not consume blocking-pool capacity; \
                 editor saves and terminal spawns run there"
            );

            drop(releases);
            for job in held {
                let _ = job.outcome().await;
            }
        });
    }

    /// A job that parks until released, so a test can hold a worker for as
    /// long as it needs without sleeping.
    fn gate() -> (mpsc::Sender<()>, impl FnOnce(&BulkCancel) + Send + 'static) {
        let (tx, rx) = mpsc::channel::<()>();
        (tx, move |_: &BulkCancel| {
            let _ = rx.recv();
        })
    }

    /// Hold both workers and return the releases plus a signal proving each
    /// job actually started.
    fn saturate(lane: &BulkTransferLane) -> (Vec<mpsc::Sender<()>>, Vec<BulkJob<()>>) {
        let tenant = lane.tenant();
        let mut releases = Vec::new();
        let mut jobs = Vec::new();
        let (started_tx, started_rx) = mpsc::channel();
        for _ in 0..ACTIVE_CAPACITY {
            let (release, park) = gate();
            let started = started_tx.clone();
            releases.push(release);
            jobs.push(
                tenant
                    .submit(move |cancel| {
                        let _ = started.send(());
                        park(cancel);
                    })
                    .expect("submit within capacity"),
            );
        }
        for _ in 0..ACTIVE_CAPACITY {
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("both workers pick up work");
        }
        (releases, jobs)
    }

    #[test]
    fn two_jobs_run_while_the_third_waits_at_position_one() {
        let lane = BulkTransferLane::new();
        let (releases, _active) = saturate(&lane);
        let tenant = lane.tenant();

        let third = tenant.submit(|_| ()).expect("third is admitted");
        assert_eq!(third.position(), Some(1));

        drop(releases);
        assert_eq!(third.wait(), BulkOutcome::Done(()));
    }

    #[test]
    fn waiting_positions_run_one_through_thirty_two() {
        let lane = BulkTransferLane::new();
        let (_releases, _active) = saturate(&lane);
        let tenant = lane.tenant();

        let waiting: Vec<_> = (0..WAITING_CAPACITY)
            .map(|_| tenant.submit(|_| ()).expect("within waiting capacity"))
            .collect();

        let positions: Vec<_> = waiting.iter().map(|job| job.position()).collect();
        let expected: Vec<_> = (1..=WAITING_CAPACITY).map(Some).collect();
        assert_eq!(positions, expected);
    }

    #[test]
    fn the_thirty_fifth_submission_is_refused_with_a_retry_hint() {
        let lane = BulkTransferLane::new();
        let (_releases, _active) = saturate(&lane);
        let tenant = lane.tenant();

        let _waiting: Vec<_> = (0..WAITING_CAPACITY)
            .map(|_| tenant.submit(|_| ()).expect("within waiting capacity"))
            .collect();

        let refused = match tenant.submit(|_| ()) {
            Ok(_) => panic!("the lane admitted work beyond its bound"),
            Err(full) => full,
        };
        assert_eq!(refused, BulkFull);
        assert_eq!(refused.retry_after_secs(), 1);
    }

    #[test]
    fn a_refusal_does_not_consume_capacity() {
        let lane = BulkTransferLane::new();
        let (releases, _active) = saturate(&lane);
        let tenant = lane.tenant();

        let waiting: Vec<_> = (0..WAITING_CAPACITY)
            .map(|_| tenant.submit(|_| ()).expect("within waiting capacity"))
            .collect();
        assert!(tenant.submit(|_| ()).is_err());

        // The refused submission must not have displaced a queued job or taken
        // a slot of its own: the survivors keep their exact ranks.
        let positions: Vec<_> = waiting.iter().map(|job| job.position()).collect();
        let expected: Vec<_> = (1..=WAITING_CAPACITY).map(Some).collect();
        assert_eq!(positions, expected);
        drop(releases);
    }

    #[test]
    fn queued_work_is_promoted_in_global_fifo_order() {
        let lane = BulkTransferLane::new();
        let (mut releases, _active) = saturate(&lane);
        // Two tenants interleave, so this pins GLOBAL order rather than any
        // per-tenant order.
        let first = lane.tenant();
        let second = lane.tenant();
        let (order_tx, order_rx) = mpsc::channel();

        let mut queued = Vec::new();
        for index in 0..6 {
            let tenant = if index % 2 == 0 { &first } else { &second };
            let tx = order_tx.clone();
            queued.push(
                tenant
                    .submit(move |_| {
                        let _ = tx.send(index);
                    })
                    .expect("within capacity"),
            );
        }
        drop(order_tx);

        // Release exactly ONE worker and keep the other held. Two workers
        // draining concurrently would let a later job report before an
        // earlier one, which pins send order rather than dequeue order and
        // fails under load rather than on a real regression.
        drop(releases.pop().expect("a held worker to release"));
        for job in queued {
            let _ = job.wait();
        }

        let observed: Vec<i32> = order_rx.iter().collect();
        assert_eq!(observed, vec![0, 1, 2, 3, 4, 5]);
        drop(releases);
    }

    #[test]
    fn positions_do_not_disclose_sibling_tenants() {
        let lane = BulkTransferLane::new();
        let (_releases, _active) = saturate(&lane);
        let loud = lane.tenant();
        let quiet = lane.tenant();

        let _crowd: Vec<_> = (0..10)
            .map(|_| loud.submit(|_| ()).expect("within capacity"))
            .collect();
        let only = quiet.submit(|_| ()).expect("within capacity");

        // Eleven jobs are queued ahead-or-alongside, but this tenant has
        // exactly one, so it must see rank 1 and learn nothing else.
        assert_eq!(only.position(), Some(1));
    }

    #[test]
    fn cancelling_queued_work_frees_capacity_and_refreshes_positions() {
        let lane = BulkTransferLane::new();
        let (releases, _active) = saturate(&lane);
        let tenant = lane.tenant();

        let first = tenant.submit(|_| ()).expect("within capacity");
        let second = tenant.submit(|_| ()).expect("within capacity");
        let third = tenant.submit(|_| ()).expect("within capacity");
        assert_eq!(second.position(), Some(2));
        assert_eq!(third.position(), Some(3));

        first.cancel();
        assert_eq!(first.position(), None);
        assert_eq!(second.position(), Some(1));
        assert_eq!(third.position(), Some(2));
        assert_eq!(first.wait(), BulkOutcome::Cancelled);

        drop(releases);
    }

    #[test]
    fn dropping_a_queued_handle_removes_it_without_running_it() {
        let lane = BulkTransferLane::new();
        let (releases, _active) = saturate(&lane);
        let tenant = lane.tenant();
        let (ran_tx, ran_rx) = mpsc::channel();

        let abandoned = tenant
            .submit(move |_| {
                let _ = ran_tx.send(());
            })
            .expect("within capacity");
        let follower = tenant.submit(|_| ()).expect("within capacity");
        assert_eq!(follower.position(), Some(2));

        drop(abandoned);
        assert_eq!(follower.position(), Some(1));

        drop(releases);
        assert_eq!(follower.wait(), BulkOutcome::Done(()));
        assert!(
            ran_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "a dropped queued job must never execute"
        );
    }

    #[test]
    fn explicit_active_cancellation_releases_a_saturated_slot() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let (started_tx, started_rx) = mpsc::channel();

        // Both workers held: one cooperatively cancellable, one inert. The
        // probe can only run if the CANCELLED slot is released, because the
        // other worker stays held for the whole test.
        let (held_release, held_park) = gate();
        let held_started = started_tx.clone();
        let _held = tenant
            .submit(move |cancel| {
                let _ = held_started.send(());
                held_park(cancel);
            })
            .expect("within capacity");

        let cancellable_started = started_tx.clone();
        let (observed_tx, observed_rx) = mpsc::channel();
        let cancellable = tenant
            .submit(move |cancel| {
                let _ = cancellable_started.send(());
                while !cancel.is_cancelled() {
                    std::thread::yield_now();
                }
                let _ = observed_tx.send(());
            })
            .expect("within capacity");

        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first job starts");
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("second job starts");

        let (probe_tx, probe_rx) = mpsc::channel();
        let probe = tenant
            .submit(move |_| {
                let _ = probe_tx.send(());
            })
            .expect("within capacity");
        assert_eq!(probe.position(), Some(1));

        cancellable.cancel();
        observed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the active job observes cancellation");
        probe_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the freed slot promotes the queued probe");
        assert_eq!(cancellable.wait(), BulkOutcome::Cancelled);

        drop(held_release);
    }

    #[test]
    fn dropping_an_active_handle_releases_a_saturated_slot() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let (started_tx, started_rx) = mpsc::channel();

        let (held_release, held_park) = gate();
        let held_started = started_tx.clone();
        let _held = tenant
            .submit(move |cancel| {
                let _ = held_started.send(());
                held_park(cancel);
            })
            .expect("within capacity");

        let owner_started = started_tx.clone();
        let owner = tenant
            .submit(move |cancel| {
                let _ = owner_started.send(());
                while !cancel.is_cancelled() {
                    std::thread::yield_now();
                }
            })
            .expect("within capacity");

        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first job starts");
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("second job starts");

        let (probe_tx, probe_rx) = mpsc::channel();
        let probe = tenant
            .submit(move |_| {
                let _ = probe_tx.send(());
            })
            .expect("within capacity");
        assert_eq!(probe.position(), Some(1));

        // Dropping the response owner is the path a disconnected browser
        // takes; it must drive the same cancellation as an explicit call.
        drop(owner);
        probe_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("owner drop frees the active slot");

        drop(held_release);
    }

    #[test]
    fn a_job_ended_at_its_no_progress_bound_reports_stalled() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant().with_stall_timeout(Duration::from_millis(25));
        // The sender stays open and silent, as a client that stops sending
        // does, so only the bound ends the receive.
        let (_silent, mut rx) = tokio::sync::mpsc::channel::<()>(1);
        let job = tenant
            .submit(move |cancel| cancel.recv(&mut rx).is_err())
            .expect("an idle lane admits");
        assert_eq!(job.wait(), BulkOutcome::Stalled);
    }

    #[test]
    fn a_stalled_job_keeps_its_stall_when_cancelled_after_it() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant().with_stall_timeout(Duration::from_millis(25));
        let (_silent, mut rx) = tokio::sync::mpsc::channel::<()>(1);
        let (stalled_tx, stalled_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let job = tenant
            .submit(move |cancel| {
                let stalled = cancel.recv(&mut rx).is_err();
                stalled_tx.send(()).unwrap();
                let _ = release_rx.recv();
                stalled
            })
            .expect("an idle lane admits");
        stalled_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the job reached its bound");
        job.cancel();
        release_tx.send(()).unwrap();
        assert_eq!(job.wait(), BulkOutcome::Stalled);
    }

    #[test]
    fn a_stalled_job_keeps_its_stall_when_its_lane_shuts_down_after_it() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant().with_stall_timeout(Duration::from_millis(25));
        let (_silent, mut rx) = tokio::sync::mpsc::channel::<()>(1);
        let (stalled_tx, stalled_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let job = tenant
            .submit(move |cancel| {
                let stalled = cancel.recv(&mut rx).is_err();
                stalled_tx.send(()).unwrap();
                let _ = release_rx.recv();
                stalled
            })
            .expect("an idle lane admits");
        stalled_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the job reached its bound");
        // The lane's drop ends its active jobs and announces the change
        // before it joins its workers, so the announcement orders the
        // release after the shutdown has reached the held job.
        let mut changes = job.tracker().changes();
        let dropping = std::thread::spawn(move || drop(lane));
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(changes.changed())
            .expect("the lane announces its shutdown");
        release_tx.send(()).unwrap();
        dropping.join().unwrap();
        assert_eq!(job.wait(), BulkOutcome::Stalled);
    }

    #[test]
    fn a_panicking_job_leaves_the_worker_serving() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();

        let exploded = tenant
            .submit(|_| panic!("bulk job panic under test"))
            .expect("within capacity");
        assert_eq!(exploded.wait(), BulkOutcome::Cancelled);

        // Sequential follow-up work would prove nothing: a surviving worker
        // serves it all while the other is dead. Requiring both workers to
        // hold a job at once is what actually detects a lost worker.
        let (releases, _held) = saturate(&lane);
        drop(releases);

        let later = tenant.submit(|_| 7u8).expect("within capacity");
        assert_eq!(later.wait(), BulkOutcome::Done(7));
    }

    #[test]
    fn a_panicking_result_destructor_leaves_the_worker_serving() {
        struct PanicsOnDrop;
        impl Drop for PanicsOnDrop {
            fn drop(&mut self) {
                panic!("result destructor panic under test");
            }
        }

        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();

        // The job must already be RUNNING when the receiver closes. Dropping
        // the handle while the job is still queued just removes it from the
        // queue, so the value is never constructed and the delivery path is
        // never exercised.
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let doomed = tenant
            .submit(move |_| {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                PanicsOnDrop
            })
            .expect("within capacity");
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the doomed job starts");

        // Closes the result receiver under a running job, so delivery has to
        // drop the returned value on the worker.
        drop(doomed);
        let _ = release_tx.send(());

        // Both workers must still hold a job at once. A sequential probe
        // would be served by whichever worker survived and would pass even
        // with the delivery boundary removed.
        let (releases, _held) = saturate(&lane);
        drop(releases);

        let later = tenant.submit(|_| 9u8).expect("within capacity");
        assert_eq!(later.wait(), BulkOutcome::Done(9));
    }

    #[test]
    fn the_bound_is_shared_across_tenants_of_one_lane() {
        let lane = BulkTransferLane::new();
        let (_releases, _active) = saturate(&lane);
        let first = lane.tenant();
        let second = lane.tenant();

        // One tenant fills the waiting capacity; a DIFFERENT tenant is then
        // refused. The bound is a property of the process, not of a tenant,
        // which is what stops a second window or a second workspace from
        // doubling the machine's transfer load.
        let _filled: Vec<_> = (0..WAITING_CAPACITY)
            .map(|_| first.submit(|_| ()).expect("within waiting capacity"))
            .collect();
        assert!(
            second.submit(|_| ()).is_err(),
            "a sibling tenant must not get its own admission budget"
        );
    }

    #[test]
    fn separate_lanes_hold_independent_bounds() {
        let first_lane = BulkTransferLane::new();
        let second_lane = BulkTransferLane::new();
        let (_first_releases, _first_active) = saturate(&first_lane);
        let first = first_lane.tenant();
        let second = second_lane.tenant();

        let _filled: Vec<_> = (0..WAITING_CAPACITY)
            .map(|_| first.submit(|_| ()).expect("within waiting capacity"))
            .collect();
        assert!(first.submit(|_| ()).is_err());

        // A standalone serve builds its own lane, so a saturated hosted
        // process must not refuse work in an unrelated process.
        let independent = second
            .submit(|_| 5u8)
            .expect("a separate lane is unaffected");
        assert_eq!(independent.wait(), BulkOutcome::Done(5));
    }

    #[test]
    fn dropping_a_tenant_clone_does_not_stop_the_lane() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        drop(lane.tenant());
        drop(lane.tenant());

        let after = tenant.submit(|_| 3u8).expect("lane still admits work");
        assert_eq!(after.wait(), BulkOutcome::Done(3));
    }

    #[test]
    fn a_captured_tenant_does_not_own_the_lane_lifetime() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let (started_tx, started_rx) = mpsc::channel();

        // The job captures a tenant clone, which is the ownership shape that
        // would close a cycle if a tenant could reach the lifecycle object.
        let captured = tenant.clone();
        let _job = tenant
            .submit(move |cancel| {
                let _ = started_tx.send(());
                while !cancel.is_cancelled() {
                    std::thread::yield_now();
                }
                drop(captured);
            })
            .expect("within capacity");
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("job starts");

        assert_eq!(
            Arc::strong_count(&lane),
            1,
            "an in-flight job must not hold an owning reference to the lane"
        );
    }

    #[test]
    fn the_final_owner_cancels_active_work_drains_the_queue_and_joins() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let (started_tx, started_rx) = mpsc::channel();
        let (never_ran_tx, never_ran_rx) = mpsc::channel();

        let mut active = Vec::new();
        for _ in 0..ACTIVE_CAPACITY {
            let started = started_tx.clone();
            active.push(
                tenant
                    .submit(move |cancel| {
                        let _ = started.send(());
                        while !cancel.is_cancelled() {
                            std::thread::yield_now();
                        }
                    })
                    .expect("within capacity"),
            );
        }
        for _ in 0..ACTIVE_CAPACITY {
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("both workers busy");
        }

        let queued = tenant
            .submit(move |_| {
                let _ = never_ran_tx.send(());
            })
            .expect("within capacity");
        assert_eq!(queued.position(), Some(1));

        // Shut down from a bounded thread: a hang here is a self-join, which
        // is the failure this whole ownership split exists to prevent.
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            drop(lane);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("final owner drop shuts down and joins both workers");

        for job in active {
            assert_eq!(job.wait(), BulkOutcome::Cancelled);
        }
        assert_eq!(queued.wait(), BulkOutcome::Cancelled);
        assert!(
            never_ran_rx
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "queued work must be drained, not executed, at shutdown"
        );
    }

    #[test]
    fn workers_carry_their_documented_names() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let (name_tx, name_rx) = mpsc::channel();

        // Saturate so both workers report, not just whichever is idle first.
        let mut jobs = Vec::new();
        let barrier = Arc::new(std::sync::Barrier::new(ACTIVE_CAPACITY));
        for _ in 0..ACTIVE_CAPACITY {
            let tx = name_tx.clone();
            let barrier = barrier.clone();
            jobs.push(
                tenant
                    .submit(move |_| {
                        let name = std::thread::current().name().map(str::to_string);
                        let _ = tx.send(name);
                        barrier.wait();
                    })
                    .expect("within capacity"),
            );
        }
        drop(name_tx);
        for job in jobs {
            let _ = job.wait();
        }

        let mut names: Vec<String> = name_rx.iter().flatten().collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "chan-bulk-transfer-0".to_string(),
                "chan-bulk-transfer-1".to_string()
            ]
        );
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// The bound on a wait the lane ends; a green run never reaches it.
    const HANG_GUARD: Duration = Duration::from_secs(10);

    /// `future`'s output, or `None` when it is still pending at the hang
    /// guard.
    fn within<F: Future>(future: F) -> Option<F::Output> {
        block_on(async { tokio::time::timeout(HANG_GUARD, future).await.ok() })
    }

    /// A staged value that tells which thread drops it, then holds that
    /// drop until released when it was given a hold.
    struct DropProbe {
        dropped: mpsc::Sender<String>,
        hold: Option<mpsc::Receiver<()>>,
    }

    impl DropProbe {
        fn new() -> (Self, mpsc::Receiver<String>) {
            let (dropped, seen) = mpsc::channel();
            (
                Self {
                    dropped,
                    hold: None,
                },
                seen,
            )
        }

        fn held() -> (Self, mpsc::Receiver<String>, mpsc::Sender<()>) {
            let (mut probe, seen) = Self::new();
            let (release, hold) = mpsc::channel();
            probe.hold = Some(hold);
            (probe, seen, release)
        }
    }

    impl Drop for DropProbe {
        fn drop(&mut self) {
            let name = std::thread::current().name().unwrap_or("").to_string();
            let _ = self.dropped.send(name);
            if let Some(hold) = self.hold.take() {
                let _ = hold.recv_timeout(HANG_GUARD);
            }
        }
    }

    fn is_worker(name: &str) -> bool {
        name.starts_with("chan-bulk-transfer-")
    }

    /// Submit a job whose first phase parks `value`, and receive the parked
    /// job; the handle it came through is dropped after the outcome.
    fn park<S: Send + 'static>(tenant: &BulkTransferTenant, value: S) -> ParkedBulkJob<S> {
        let job = tenant
            .submit_parking(move |_| Staging::<S, ()>::Park(value))
            .expect("within capacity");
        match job.wait() {
            BulkOutcome::Done(Staged::Parked(parked)) => parked,
            _ => panic!("the job parks"),
        }
    }

    /// What resumed work that ends its job delivered, its value taken out
    /// of [`Staged::Done`]: the outcome the job's end reports.
    fn delivered<T>(outcome: BulkOutcome<Staged<(), T>>) -> BulkOutcome<T> {
        match outcome {
            BulkOutcome::Done(Staged::Done(value)) => BulkOutcome::Done(value),
            BulkOutcome::Done(Staged::Parked(_)) => panic!("the resumed work ends its job"),
            BulkOutcome::ClientCancelled => BulkOutcome::ClientCancelled,
            BulkOutcome::Cancelled => BulkOutcome::Cancelled,
            BulkOutcome::Stalled => BulkOutcome::Stalled,
        }
    }

    /// Wait for the lane's counts to reach `counts`, as `(holding a slot,
    /// waiting)`.
    fn counts_reach(tenant: &BulkTransferTenant, counts: (usize, usize)) {
        let mut changes = test_support::lane_changes(tenant);
        let reached = within(async {
            while test_support::lane_counts(tenant) != counts {
                changes.changed().await.expect("the lane is alive");
            }
        });
        assert!(
            reached.is_some(),
            "the lane's counts stayed at {:?}, not {counts:?}",
            test_support::lane_counts(tenant)
        );
    }

    /// Hold a lane worker in the delivery of a job's result, after the job
    /// released its slot. The job's handle is dropped while the job runs, so
    /// its delivery, on the worker, drops the value the job returns, and
    /// that drop waits for the sender this answers. Answers once the worker
    /// is held.
    fn hold_a_worker_in_delivery(tenant: &BulkTransferTenant) -> mpsc::Sender<()> {
        let (probe, dropped, release) = DropProbe::held();
        let (running_tx, running) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        let job = tenant
            .submit(move |_| {
                let _ = running_tx.send(());
                let _ = wait.recv_timeout(HANG_GUARD);
                probe
            })
            .expect("a slot is free");
        running.recv_timeout(HANG_GUARD).expect("the job runs");
        drop(job);
        go.send(()).unwrap();
        let name = dropped
            .recv_timeout(HANG_GUARD)
            .expect("the delivery drops the returned value");
        assert!(is_worker(&name), "{name}");
        release
    }

    /// The name of the lane total a job was counted in.
    fn total_name(total: Option<&'static chan_metrics::Total>) -> &'static str {
        let named: [(&'static chan_metrics::Total, &'static str); 4] = [
            (&METRIC_FINISHED, "finished"),
            (&METRIC_CANCELLED, "cancelled"),
            (&METRIC_STALLED, "stalled"),
            (&METRIC_PANICKED, "panicked"),
        ];
        let Some(total) = total else {
            return "not counted";
        };
        named
            .into_iter()
            .find(|(candidate, _)| std::ptr::eq(*candidate, total))
            .map_or("another total", |(_, name)| name)
    }

    /// A parked job holds its slot: with two parked, a third job waits and
    /// the thirty-fifth is refused. A resumed job still runs, although both
    /// slots are parked and the queue is full, because it runs on its own
    /// slot; the slot frees when the resumed work returns, which is what
    /// lets the third job run.
    #[test]
    fn a_parked_job_keeps_its_slot_until_its_resumed_work_returns() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let first = park(&tenant, 1u8);
        let second = park(&tenant, 2u8);
        assert_eq!(test_support::lane_counts(&tenant), (2, 0));

        let third = tenant.submit(|_| 3u8).expect("a waiting place is free");
        assert_eq!(third.position(), Some(1));
        let waiting: Vec<_> = (1..WAITING_CAPACITY)
            .map(|_| tenant.submit(|_| 0u8).expect("within waiting capacity"))
            .collect();
        assert!(
            tenant.submit(|_| 0u8).is_err(),
            "two parked jobs and thirty-two waiting fill the lane"
        );

        let (started_tx, started_rx) = mpsc::channel();
        let (release, hold) = mpsc::channel::<()>();
        let resumed = first.resume_parking(move |value, _| {
            started_tx
                .send(std::thread::current().name().map(str::to_string))
                .unwrap();
            let _ = hold.recv_timeout(HANG_GUARD);
            Staging::<(), _>::Done(value + 10)
        });
        let name = started_rx
            .recv_timeout(HANG_GUARD)
            .expect("the resumed work runs while both slots are parked")
            .unwrap_or_default();
        assert!(is_worker(&name), "{name}");
        assert_eq!(
            (test_support::lane_counts(&tenant), third.position()),
            ((2, WAITING_CAPACITY), Some(1)),
            "the resumed work runs on the slot its job held"
        );

        release.send(()).unwrap();
        assert_eq!(
            delivered(block_on(resumed.outcome())),
            BulkOutcome::Done(11)
        );
        assert_eq!(
            third.wait(),
            BulkOutcome::Done(3),
            "the freed slot runs the third job"
        );
        for job in waiting {
            assert_eq!(job.wait(), BulkOutcome::Done(0));
        }
        drop(second);
        counts_reach(&tenant, (0, 0));
    }

    /// Resumed work that ends its job runs on a lane worker and delivers its
    /// value, and the job's handle, dropped once it delivered the parked
    /// job, did not cancel it: the work claims finalization.
    #[test]
    fn resumed_work_runs_on_a_worker_and_claims_after_the_handle_is_gone() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let mut job = tenant
            .submit_parking(|_| Staging::<_, ()>::Park("staged"))
            .expect("an idle lane admits");
        let parked = match block_on(job.settled()) {
            BulkOutcome::Done(Staged::Parked(parked)) => parked,
            _ => panic!("the job parks"),
        };
        drop(job);
        assert_eq!(*parked.staged(), "staged");
        let resumed = parked.resume_parking(|value, cancel| {
            Staging::<(), _>::Done((
                std::thread::current().name().map(str::to_string),
                value,
                cancel.begin_finalization().is_ok(),
            ))
        });
        let BulkOutcome::Done((name, value, claimed)) = delivered(block_on(resumed.outcome()))
        else {
            panic!("the resumed work delivers its value");
        };
        assert!(is_worker(name.as_deref().unwrap_or("")), "{name:?}");
        assert_eq!((value, claimed), ("staged", true));
        counts_reach(&tenant, (0, 0));
    }

    /// A parked job dropped unresumed has its value dropped on a lane
    /// worker, and its slot stays taken until that drop has finished: a job
    /// submitted meanwhile waits behind it.
    #[test]
    fn a_parked_job_dropped_unresumed_drops_its_value_on_a_worker_first() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let (probe, dropped, release) = DropProbe::held();
        let parked = park(&tenant, probe);
        let other = park(&tenant, ());

        drop(parked);
        let name = dropped
            .recv_timeout(HANG_GUARD)
            .expect("the dropped job's value is dropped");
        assert!(is_worker(&name), "{name}");
        let follower = tenant.submit(|_| ()).expect("a waiting place is free");
        assert_eq!(
            (test_support::lane_counts(&tenant), follower.position()),
            ((2, 1), Some(1)),
            "the slot is held while the value's drop runs"
        );
        release.send(()).unwrap();
        assert_eq!(follower.wait(), BulkOutcome::Done(()));
        drop(other);
        counts_reach(&tenant, (0, 0));
    }

    /// A parked job dropped unresumed is ended at the drop, before a worker
    /// removes its value: while that removal runs, a client's cancel of the
    /// job answers not found, and once it ends the job is counted as
    /// cancelled, not finished. One job answers the cancel and the other is
    /// only counted, since a cancel that went through would itself count a
    /// job as cancelled.
    #[test]
    fn a_parked_job_dropped_unresumed_is_ended_before_its_value_is_removed() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let park_watched = |probe: DropProbe| {
            let mut job = tenant
                .submit_parking(move |_| Staging::<_, ()>::Park(probe))
                .expect("within capacity");
            let cancel = job.client_cancel();
            test_support::watch_counted(&cancel);
            match block_on(job.settled()) {
                BulkOutcome::Done(Staged::Parked(parked)) => (parked, cancel),
                _ => panic!("the job parks"),
            }
        };
        let (probe, asked_dropped, release) = DropProbe::held();
        let (asked, asked_cancel) = park_watched(probe);
        let (probe, counted_dropped) = DropProbe::new();
        let (counted, counted_cancel) = park_watched(probe);

        drop(asked);
        let name = asked_dropped
            .recv_timeout(HANG_GUARD)
            .expect("the dropped job's value is dropped");
        assert!(is_worker(&name), "{name}");
        // The removal is held on its worker: the job still holds its slot.
        assert_eq!(test_support::lane_counts(&tenant), (2, 0));
        let answered = asked_cancel.cancel();

        drop(counted);
        let name = counted_dropped
            .recv_timeout(HANG_GUARD)
            .expect("the dropped job's value is dropped");
        assert!(is_worker(&name), "{name}");
        release.send(()).unwrap();
        // The lane's drop joins its workers, so both jobs' metrics have
        // counted them by the time it returns.
        let (joined_tx, joined) = mpsc::channel();
        let dropping = std::thread::spawn(move || {
            drop(lane);
            let _ = joined_tx.send(());
        });
        joined
            .recv_timeout(HANG_GUARD)
            .expect("the lane's drop joins its workers");
        dropping.join().unwrap();

        assert_eq!(
            (
                answered,
                total_name(test_support::counted_in(&asked_cancel)),
                total_name(test_support::counted_in(&counted_cancel)),
            ),
            (ClientCancelResult::NotFound, "cancelled", "cancelled")
        );
        assert_eq!(test_support::lane_counts(&tenant), (0, 0));
    }

    /// A client's cancel ends a parked job: it is requested, the wait on
    /// `cancelled` resolves, `abandon` says the client cancelled, and the
    /// value is dropped on a worker.
    #[test]
    fn a_client_cancel_ends_a_parked_job() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let (probe, dropped) = DropProbe::new();
        let mut job = tenant
            .submit_parking(move |_| Staging::<_, ()>::Park(probe))
            .expect("an idle lane admits");
        let cancel = job.client_cancel();
        let parked = match block_on(job.settled()) {
            BulkOutcome::Done(Staged::Parked(parked)) => parked,
            _ => panic!("the job parks"),
        };
        assert_eq!(cancel.cancel(), ClientCancelResult::Requested);
        within(parked.cancelled()).expect("a client's cancel ends the parked wait");
        assert_eq!(parked.abandon::<()>(), BulkOutcome::ClientCancelled);
        let name = dropped
            .recv_timeout(HANG_GUARD)
            .expect("the value is dropped");
        assert!(is_worker(&name), "{name}");
        counts_reach(&tenant, (0, 0));
        drop(job);
    }

    /// A job's handle dropped while the job stages cancels it; the value
    /// the stage parks anyway is removed on a worker, and the slot is
    /// released.
    #[test]
    fn a_handle_dropped_before_its_parked_outcome_removes_the_value_on_a_worker() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let (probe, dropped) = DropProbe::new();
        let (staging_tx, staging_rx) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        let (seen_tx, seen_rx) = mpsc::channel();
        let job = tenant
            .submit_parking(move |cancel| {
                staging_tx.send(()).unwrap();
                let _ = wait.recv_timeout(HANG_GUARD);
                let _ = seen_tx.send(cancel.is_cancelled());
                Staging::<_, ()>::Park(probe)
            })
            .expect("an idle lane admits");
        staging_rx.recv_timeout(HANG_GUARD).expect("the job stages");
        drop(job);
        go.send(()).unwrap();
        assert_eq!(
            seen_rx.recv_timeout(HANG_GUARD),
            Ok(true),
            "the drop cancelled the job"
        );
        let name = dropped
            .recv_timeout(HANG_GUARD)
            .expect("the value is dropped");
        assert!(is_worker(&name), "{name}");
        counts_reach(&tenant, (0, 0));
    }

    /// A lane that shuts down ends a parked job's wait; a resume after it
    /// runs nothing, answers `Cancelled` and drops the value where it
    /// stands, as a parked job dropped after the shutdown does. Nothing is
    /// left holding a slot.
    #[test]
    fn a_lane_shutdown_ends_a_parked_job() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let (resumed_probe, resumed_dropped) = DropProbe::new();
        let (dropped_probe, dropped_dropped) = DropProbe::new();
        let resumed = park(&tenant, resumed_probe);
        let dropped = park(&tenant, dropped_probe);

        let (joined_tx, joined) = mpsc::channel();
        let dropping = std::thread::spawn(move || {
            drop(lane);
            let _ = joined_tx.send(());
        });
        within(resumed.cancelled()).expect("the shutdown ends the parked wait");
        joined
            .recv_timeout(HANG_GUARD)
            .expect("the lane's drop joins its workers");
        dropping.join().unwrap();

        let here = std::thread::current().name().unwrap_or("").to_string();
        let (ran_tx, ran_rx) = mpsc::channel();
        let outcome = within(
            resumed
                .resume_parking(move |_, _| {
                    let _ = ran_tx.send(());
                    Staging::<(), ()>::Done(())
                })
                .outcome(),
        );
        assert_eq!(
            outcome.map(delivered),
            Some(BulkOutcome::Cancelled),
            "a resume after shutdown answers at once"
        );
        assert!(ran_rx.try_recv().is_err(), "a resume after shutdown ran");
        assert_eq!(resumed_dropped.try_recv().as_deref(), Ok(here.as_str()));
        drop(dropped);
        assert_eq!(dropped_dropped.try_recv().as_deref(), Ok(here.as_str()));
        assert_eq!(test_support::lane_counts(&tenant), (0, 0));
    }

    /// A worker that finds both resumed work and the lane's shutdown runs
    /// the resumed work first. A parked job dropped while one worker is in
    /// a delivery and the other runs a job leaves its removal waiting; the
    /// lane then shuts down, and when the workers come back the removal
    /// still drops the value on a worker and releases the slot, instead of
    /// leaving both to whatever drops the lane's shared state last.
    #[test]
    fn resumed_work_waiting_at_a_shutdown_runs_on_a_worker() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let (probe, dropped) = DropProbe::new();
        let parked = park(&tenant, probe);
        let release_delivery = hold_a_worker_in_delivery(&tenant);
        let (running_tx, running) = mpsc::channel();
        let (finish, wait) = mpsc::channel::<()>();
        let job = tenant
            .submit(move |_| {
                let _ = running_tx.send(());
                let _ = wait.recv_timeout(HANG_GUARD);
            })
            .expect("a slot is free");
        running
            .recv_timeout(HANG_GUARD)
            .expect("the other worker runs the job");
        assert_eq!(test_support::lane_counts(&tenant), (2, 0));

        drop(parked);
        assert_eq!(
            tenant.shared.lock().resumed.len(),
            1,
            "both workers are busy, so the removal waits"
        );
        let mut changes = test_support::lane_changes(&tenant);
        let (joined_tx, joined) = mpsc::channel();
        let dropping = std::thread::spawn(move || {
            drop(lane);
            let _ = joined_tx.send(());
        });
        within(async {
            while !tenant.shared.lock().shutdown {
                changes
                    .changed()
                    .await
                    .expect("the lane announces its shutdown");
            }
        })
        .expect("the lane begins its shutdown");
        assert_eq!(
            tenant.shared.lock().resumed.len(),
            1,
            "the removal is still waiting at the shutdown"
        );
        assert!(dropped.try_recv().is_err(), "the value was dropped early");

        release_delivery.send(()).unwrap();
        finish.send(()).unwrap();
        joined
            .recv_timeout(HANG_GUARD)
            .expect("the lane's drop joins its workers");
        dropping.join().unwrap();

        // The tenant still holds the lane's shared state, so the value was
        // not dropped with the work left in it.
        assert_eq!(
            dropped.try_recv().map(|name| is_worker(&name)),
            Ok(true),
            "the dropped job's value is dropped on a worker before the workers leave"
        );
        assert_eq!(test_support::lane_counts(&tenant), (0, 0));
        assert_eq!(job.wait(), BulkOutcome::Cancelled);
        drop(tenant);
    }

    /// Resumed work is taken before queued work: with a resumed job and a
    /// queued job both waiting for the one worker that comes free, the
    /// resumed one runs first.
    #[test]
    fn resumed_work_is_taken_before_queued_work() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let parked = park(&tenant, ());
        let first = hold_a_worker_in_delivery(&tenant);
        let second = hold_a_worker_in_delivery(&tenant);
        assert_eq!(
            test_support::lane_counts(&tenant),
            (1, 0),
            "only the parked job holds a slot"
        );

        let (ran_tx, ran) = mpsc::channel();
        let queued = tenant
            .submit({
                let ran_tx = ran_tx.clone();
                move |_| {
                    let _ = ran_tx.send("queued");
                }
            })
            .expect("a slot is free");
        assert_eq!(queued.position(), Some(1), "no worker is free to take it");
        let resumed = parked.resume_parking(move |(), _| {
            let _ = ran_tx.send("resumed");
            Staging::<(), ()>::Done(())
        });

        first.send(()).unwrap();
        let order: Vec<_> = (0..2)
            .map(|_| {
                ran.recv_timeout(HANG_GUARD)
                    .expect("the freed worker runs both")
            })
            .collect();
        assert_eq!(order, ["resumed", "queued"]);

        second.send(()).unwrap();
        assert_eq!(
            within(resumed.outcome()).map(delivered),
            Some(BulkOutcome::Done(()))
        );
        assert_eq!(within(queued.outcome()), Some(BulkOutcome::Done(())));
        counts_reach(&tenant, (0, 0));
    }

    /// Resumed and not yet claimed, a job is still cancelled: its work's
    /// claim fails and the outcome is the cancel. Once the work claimed, a
    /// client's cancel is not cancellable and the value is delivered, and a
    /// lane dropped meanwhile waits for the work to finish.
    #[test]
    fn a_resumed_job_is_cancellable_until_its_claim() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let resume_held = |claim_first: bool| {
            let mut job = tenant
                .submit_parking(|_| Staging::<_, ()>::Park(()))
                .expect("within capacity");
            let cancel = job.client_cancel();
            let parked = match block_on(job.settled()) {
                BulkOutcome::Done(Staged::Parked(parked)) => parked,
                _ => panic!("the job parks"),
            };
            let (at_tx, at_rx) = mpsc::channel();
            let (go, wait) = mpsc::channel::<()>();
            let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let done = Arc::clone(&finished);
            let resumed = parked.resume_parking(move |(), signal| {
                let early = claim_first && signal.begin_finalization().is_ok();
                at_tx.send(()).unwrap();
                let _ = wait.recv_timeout(HANG_GUARD);
                let claimed = early || signal.begin_finalization().is_ok();
                done.store(true, Ordering::SeqCst);
                Staging::<(), _>::Done(claimed)
            });
            at_rx
                .recv_timeout(HANG_GUARD)
                .expect("the resumed work runs");
            (cancel, resumed, go, finished)
        };

        let (cancel, resumed, go, _) = resume_held(false);
        assert_eq!(cancel.cancel(), ClientCancelResult::Requested);
        go.send(()).unwrap();
        assert_eq!(
            delivered(block_on(resumed.outcome())),
            BulkOutcome::ClientCancelled
        );

        let (cancel, resumed, go, _) = resume_held(true);
        assert_eq!(cancel.cancel(), ClientCancelResult::NotCancellable);
        go.send(()).unwrap();
        assert_eq!(
            delivered(block_on(resumed.outcome())),
            BulkOutcome::Done(true)
        );
        counts_reach(&tenant, (0, 0));

        let (_cancel, resumed, go, finished) = resume_held(true);
        let mut changes = test_support::lane_changes(&tenant);
        let dropping = {
            let finished = Arc::clone(&finished);
            std::thread::spawn(move || {
                drop(lane);
                finished.load(Ordering::SeqCst)
            })
        };
        within(async {
            while !tenant.shared.lock().shutdown {
                changes
                    .changed()
                    .await
                    .expect("the lane announces its shutdown");
            }
        })
        .expect("the lane begins its shutdown");
        assert!(!finished.load(Ordering::SeqCst));
        go.send(()).unwrap();
        assert!(
            dropping.join().unwrap(),
            "the lane's drop returned before the claimed work finished"
        );
        assert_eq!(
            delivered(block_on(resumed.outcome())),
            BulkOutcome::Done(true)
        );
        assert_eq!(test_support::lane_counts(&tenant), (0, 0));
    }

    /// Park `probe` under a job whose metrics are watched, and answer the
    /// parked job with the job's cancel capability.
    fn park_watched(
        tenant: &BulkTransferTenant,
        probe: DropProbe,
    ) -> (ParkedBulkJob<DropProbe>, BulkClientCancel) {
        let mut job = tenant
            .submit_parking(move |_| Staging::<_, ()>::Park(probe))
            .expect("within capacity");
        let cancel = job.client_cancel();
        test_support::watch_counted(&cancel);
        match block_on(job.settled()) {
            BulkOutcome::Done(Staged::Parked(parked)) => (parked, cancel),
            _ => panic!("the job parks"),
        }
    }

    /// Drop `lane`, which joins its workers: every job a worker released
    /// has been counted by its metrics by the time this returns.
    fn join_lane(lane: Arc<BulkTransferLane>) {
        let (joined_tx, joined) = mpsc::channel();
        let dropping = std::thread::spawn(move || {
            drop(lane);
            let _ = joined_tx.send(());
        });
        joined
            .recv_timeout(HANG_GUARD)
            .expect("the lane's drop joins its workers");
        dropping.join().unwrap();
    }

    /// A claim made after a cancel loses: it answers why the job ended, the
    /// staged value is dropped on a lane worker, and the slot stays taken
    /// until that drop has finished. The job is counted as cancelled.
    #[test]
    fn a_claim_after_a_cancel_loses_and_removes_the_value_before_the_slot_frees() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let (probe, dropped, release) = DropProbe::held();
        let (parked, cancel) = park_watched(&tenant, probe);
        assert_eq!(cancel.cancel(), ClientCancelResult::Requested);

        let lost = parked.claim::<()>();
        assert!(
            matches!(lost, Err(BulkOutcome::ClientCancelled)),
            "a claim after a client's cancel answers the cancel"
        );
        let name = dropped
            .recv_timeout(HANG_GUARD)
            .expect("the value of a lost claim is dropped");
        assert!(is_worker(&name), "{name}");
        assert_eq!(
            test_support::lane_counts(&tenant),
            (1, 0),
            "the slot is held while the value's drop runs"
        );
        release.send(()).unwrap();
        counts_reach(&tenant, (0, 0));
        join_lane(lane);
        assert_eq!(total_name(test_support::counted_in(&cancel)), "cancelled");
    }

    /// A claim that wins is not changed by what ends a parked job: a
    /// client's cancel answers not cancellable, the job's handle dropped
    /// ends nothing, and a lane that shuts down does not wait for the job
    /// and does not end it. The owner still holds the staged value and the
    /// slot after each; dropped after the shutdown, the value goes where it
    /// stands, there being no worker left, and the job is counted as
    /// finished.
    #[test]
    fn a_claimed_job_is_not_ended_by_a_cancel_a_dropped_handle_or_a_shutdown() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let (probe, dropped) = DropProbe::new();
        let mut job = tenant
            .submit_parking(move |_| Staging::<_, ()>::Park(probe))
            .expect("an idle lane admits");
        let cancel = job.client_cancel();
        test_support::watch_counted(&cancel);
        let parked = match block_on(job.settled()) {
            BulkOutcome::Done(Staged::Parked(parked)) => parked,
            _ => panic!("the job parks"),
        };
        let Ok(mut claimed) = parked.claim::<()>() else {
            panic!("a running job's claim wins");
        };

        assert_eq!(cancel.cancel(), ClientCancelResult::NotCancellable);
        drop(job);
        let (joined_tx, joined) = mpsc::channel();
        let dropping = std::thread::spawn(move || {
            drop(lane);
            let _ = joined_tx.send(());
        });
        joined
            .recv_timeout(HANG_GUARD)
            .expect("the lane's drop does not wait for a claimed job");
        dropping.join().unwrap();
        assert_eq!(
            (
                dropped.try_recv().is_err(),
                test_support::lane_counts(&tenant),
                cancel.cancel(),
            ),
            (true, (1, 0), ClientCancelResult::NotCancellable),
            "(the value is still held, the slot is still taken, a cancel after the shutdown)"
        );

        let staged = claimed
            .take_staged()
            .expect("the claimed job holds its value");
        assert!(claimed.take_staged().is_none(), "the value is taken once");
        claimed.put_back(staged);
        let here = std::thread::current().name().unwrap_or("").to_string();
        drop(claimed);
        assert_eq!(dropped.try_recv().as_deref(), Ok(here.as_str()));
        assert_eq!(test_support::lane_counts(&tenant), (0, 0));
        assert_eq!(total_name(test_support::counted_in(&cancel)), "finished");
    }

    /// A claimed job holds its slot until it is dropped, and its drop sends
    /// the staged value to a lane worker: the slot stays taken, and a job
    /// submitted meanwhile waits, until that worker's drop of the value has
    /// finished. The job is counted as finished, not cancelled.
    #[test]
    fn a_claimed_job_keeps_its_slot_until_its_value_is_dropped_on_a_worker() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let (probe, dropped, release) = DropProbe::held();
        let (parked, cancel) = park_watched(&tenant, probe);
        let other = park(&tenant, ());
        let Ok(mut claimed) = parked.claim::<()>() else {
            panic!("a running job's claim wins");
        };
        let follower = tenant.submit(|_| ()).expect("a waiting place is free");
        assert_eq!(
            (test_support::lane_counts(&tenant), follower.position()),
            ((2, 1), Some(1)),
            "a claimed job holds its slot"
        );
        let staged = claimed
            .take_staged()
            .expect("the claimed job holds its value");
        assert_eq!(
            test_support::lane_counts(&tenant),
            (2, 1),
            "the slot is the job's, with or without its value"
        );
        claimed.put_back(staged);

        drop(claimed);
        let name = dropped
            .recv_timeout(HANG_GUARD)
            .expect("the claimed job's value is dropped");
        assert!(is_worker(&name), "{name}");
        assert_eq!(
            (test_support::lane_counts(&tenant), follower.position()),
            ((2, 1), Some(1)),
            "the slot is held while the value's drop runs"
        );
        release.send(()).unwrap();
        assert_eq!(follower.wait(), BulkOutcome::Done(()));
        drop(other);
        counts_reach(&tenant, (0, 0));
        join_lane(lane);
        assert_eq!(total_name(test_support::counted_in(&cancel)), "finished");
    }

    /// A claimed job whose owner unwinds releases its slot all the same,
    /// its value dropped on a worker first; one whose value its owner took
    /// out and consumed releases the slot too.
    #[test]
    fn a_claimed_job_dropped_in_an_unwind_releases_its_slot() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let (probe, dropped) = DropProbe::new();
        let Ok(claimed) = park(&tenant, probe).claim::<()>() else {
            panic!("a running job's claim wins");
        };
        let unwound = catch_unwind(AssertUnwindSafe(move || {
            let _owned = claimed;
            panic!("the owner of a claimed job unwinds");
        }));
        assert!(unwound.is_err());
        let name = dropped
            .recv_timeout(HANG_GUARD)
            .expect("the value is dropped");
        assert!(is_worker(&name), "{name}");
        counts_reach(&tenant, (0, 0));

        let Ok(mut emptied) = park(&tenant, ()).claim::<()>() else {
            panic!("a running job's claim wins");
        };
        assert!(emptied.take_staged().is_some());
        assert_eq!(test_support::lane_counts(&tenant), (1, 0));
        drop(emptied);
        counts_reach(&tenant, (0, 0));
    }

    /// `outcome` with its value left out, to compare outcomes whose values
    /// do not compare.
    fn without_value<T>(outcome: BulkOutcome<T>) -> BulkOutcome<()> {
        match outcome {
            BulkOutcome::Done(_) => BulkOutcome::Done(()),
            BulkOutcome::Cancelled => BulkOutcome::Cancelled,
            BulkOutcome::ClientCancelled => BulkOutcome::ClientCancelled,
            BulkOutcome::Stalled => BulkOutcome::Stalled,
        }
    }

    /// Submit a job that parks at once with nothing staged, resume it with
    /// work that parks `value` again, and answer the job parked again with
    /// the job's cancel capability.
    fn park_twice<S: Send + 'static>(
        tenant: &BulkTransferTenant,
        value: S,
    ) -> (ParkedBulkJob<S>, BulkClientCancel) {
        let mut job = tenant
            .submit_parking(|_| Staging::<_, ()>::Park(()))
            .expect("within capacity");
        let cancel = job.client_cancel();
        let first = match block_on(job.settled()) {
            BulkOutcome::Done(Staged::Parked(parked)) => parked,
            _ => panic!("the job parks"),
        };
        let resumed = first.resume_parking(move |(), _| Staging::<_, ()>::Park(value));
        match within(resumed.outcome()) {
            Some(BulkOutcome::Done(Staged::Parked(again))) => (again, cancel),
            _ => panic!("the resumed work parks the job again"),
        }
    }

    /// Resumed work that parks keeps the job's slot, as a first phase that
    /// parks does: it runs on a worker, and the job parked again holds the
    /// value it staged on the slot the job has held since it was admitted,
    /// with no worker held, so other work runs meanwhile. That second park
    /// is resumed as a first one is, and its work's return frees the slot.
    #[test]
    fn a_job_resumed_with_parking_work_parks_again() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();
        let parked = park(&tenant, 1u8);
        let first = test_support::lane_counts(&tenant);
        let (ran_tx, ran) = mpsc::channel();
        let resumed = parked.resume_parking(move |value, _| {
            let _ = ran_tx.send(std::thread::current().name().map(str::to_string));
            Staging::<_, ()>::Park(value + 1)
        });
        let name = ran
            .recv_timeout(HANG_GUARD)
            .expect("the resumed work runs")
            .unwrap_or_default();
        assert!(is_worker(&name), "{name}");
        let again = match within(resumed.outcome()) {
            Some(BulkOutcome::Done(Staged::Parked(again))) => again,
            _ => panic!("the resumed work parks the job again"),
        };
        let second = test_support::lane_counts(&tenant);
        let others: Vec<_> = (0..ACTIVE_CAPACITY)
            .map(|_| tenant.submit(|_| ()).expect("a waiting place is free"))
            .collect();
        let ran = others
            .into_iter()
            .map(BulkJob::wait)
            .filter(|outcome| *outcome == BulkOutcome::Done(()))
            .count();
        let beside = test_support::lane_counts(&tenant);
        let value = *again.staged();
        let ended = delivered(block_on(
            again
                .resume_parking(|value, _| Staging::<(), _>::Done(value + 10))
                .outcome(),
        ));
        counts_reach(&tenant, (0, 0));
        assert_eq!(
            (first, second, value, ran, beside, ended),
            (
                (1, 0),
                (1, 0),
                2,
                ACTIVE_CAPACITY,
                (1, 0),
                BulkOutcome::Done(12)
            ),
            "(the lane parked once, parked again, the value parked again, the jobs that ran \
             meanwhile, the lane after them, the second resume's outcome)"
        );
    }

    /// A job parked again is ended, claimed and dropped as a job parked once
    /// is: after a client's cancel its wait on `cancelled` ends and
    /// `abandon` says the client cancelled, its value removed on a worker
    /// before the slot frees; its claim wins, after which a cancel is not
    /// cancellable, and its value goes to a worker when the claimed job is
    /// dropped; and dropped unresumed, its value is removed on a worker,
    /// the slot held until that removal has ended.
    #[test]
    fn a_job_parked_again_is_abandoned_claimed_and_dropped_as_a_first_park() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant();

        let (probe, dropped, release) = DropProbe::held();
        let (again, cancel) = park_twice(&tenant, probe);
        assert_eq!(cancel.cancel(), ClientCancelResult::Requested);
        within(again.cancelled()).expect("a client's cancel ends the wait of a job parked again");
        assert_eq!(again.abandon::<()>(), BulkOutcome::ClientCancelled);
        let name = dropped
            .recv_timeout(HANG_GUARD)
            .expect("the abandoned job's value is dropped");
        assert!(is_worker(&name), "{name}");
        assert_eq!(
            test_support::lane_counts(&tenant),
            (1, 0),
            "the slot is held while the abandoned value's drop runs"
        );
        release.send(()).unwrap();
        counts_reach(&tenant, (0, 0));

        let (probe, dropped, release) = DropProbe::held();
        let (again, cancel) = park_twice(&tenant, probe);
        let Ok(claimed) = again.claim::<()>() else {
            panic!("a running job's claim wins after a second park");
        };
        assert_eq!(
            (
                cancel.cancel(),
                test_support::finalizing_jobs(&tenant),
                test_support::lane_counts(&tenant)
            ),
            (ClientCancelResult::NotCancellable, 1, (1, 0)),
            "(a cancel after the claim, the jobs finalizing, the lane)"
        );
        drop(claimed);
        let name = dropped
            .recv_timeout(HANG_GUARD)
            .expect("the claimed job's value is dropped");
        assert!(is_worker(&name), "{name}");
        assert_eq!(test_support::lane_counts(&tenant), (1, 0));
        release.send(()).unwrap();
        counts_reach(&tenant, (0, 0));

        let (probe, dropped, release) = DropProbe::held();
        let (again, cancel) = park_twice(&tenant, probe);
        drop(again);
        let name = dropped
            .recv_timeout(HANG_GUARD)
            .expect("the dropped job's value is dropped");
        assert!(is_worker(&name), "{name}");
        assert_eq!(
            (test_support::lane_counts(&tenant), cancel.cancel()),
            ((1, 0), ClientCancelResult::NotFound),
            "(the lane while the dropped value's removal runs, a cancel then)"
        );
        release.send(()).unwrap();
        counts_reach(&tenant, (0, 0));
    }

    /// A job that ends while its resumed work runs, the work then parking
    /// it again anyway, delivers why it ended, and what the work parked is
    /// removed on a worker, on the slot the job still holds, before the slot
    /// is free: for a client's cancel, for the resumed job's handle dropped,
    /// and for a stall of the work's own wait.
    #[test]
    fn a_job_ended_while_its_resumed_work_runs_removes_what_the_work_parks() {
        let lane = BulkTransferLane::new();
        let tenant = lane.tenant().with_stall_timeout(Duration::from_millis(50));
        let mut seen = Vec::new();
        for ending in ["a client's cancel", "a dropped handle", "a stall"] {
            let mut job = tenant
                .submit_parking(|_| Staging::<_, ()>::Park(()))
                .expect("within capacity");
            let cancel = job.client_cancel();
            let parked = match block_on(job.settled()) {
                BulkOutcome::Done(Staged::Parked(parked)) => parked,
                _ => panic!("the job parks"),
            };
            let (probe, dropped, release) = DropProbe::held();
            let (at_tx, at) = mpsc::channel();
            let (go, wait) = mpsc::channel::<()>();
            let resumed = parked.resume_parking(move |(), signal| {
                if ending == "a stall" {
                    let (_sender, mut rx) = tokio::sync::mpsc::channel::<()>(1);
                    let _ = signal.recv(&mut rx);
                } else {
                    at_tx.send(()).unwrap();
                    let _ = wait.recv_timeout(HANG_GUARD);
                }
                Staging::<_, ()>::Park(probe)
            });
            let outcome = match ending {
                "a client's cancel" => {
                    at.recv_timeout(HANG_GUARD).expect("the resumed work runs");
                    assert_eq!(cancel.cancel(), ClientCancelResult::Requested);
                    go.send(()).unwrap();
                    within(resumed.outcome()).map(without_value)
                }
                "a dropped handle" => {
                    at.recv_timeout(HANG_GUARD).expect("the resumed work runs");
                    drop(resumed);
                    go.send(()).unwrap();
                    None
                }
                _ => within(resumed.outcome()).map(without_value),
            };
            let name = dropped
                .recv_timeout(HANG_GUARD)
                .expect("what the work parked is dropped");
            let held = test_support::lane_counts(&tenant);
            release.send(()).unwrap();
            counts_reach(&tenant, (0, 0));
            seen.push((ending, outcome, is_worker(&name), held));
        }
        assert_eq!(
            seen,
            vec![
                (
                    "a client's cancel",
                    Some(BulkOutcome::ClientCancelled),
                    true,
                    (1, 0)
                ),
                ("a dropped handle", None, true, (1, 0)),
                ("a stall", Some(BulkOutcome::Stalled), true, (1, 0)),
            ],
            "(the ending, the outcome, the value dropped on a worker, the lane while it was \
             dropped)"
        );
    }

    /// A lane that shuts down with resumed work that parks the job again
    /// runs that work on a worker, whether it was waiting for one or
    /// already running: the shutdown ended the job, so its outcome is
    /// `Cancelled`, and what the work parked is dropped on the worker, there
    /// being no worker left to remove it on a slot. Nothing is left holding
    /// a slot.
    #[test]
    fn a_lane_shutdown_ends_resumed_work_that_parks_again() {
        let mut seen = Vec::new();
        for waiting in [true, false] {
            let lane = BulkTransferLane::new();
            let tenant = lane.tenant();
            let parked = park(&tenant, ());
            let busy = waiting.then(|| {
                let delivery = hold_a_worker_in_delivery(&tenant);
                let (running_tx, running) = mpsc::channel();
                let (finish, hold) = mpsc::channel::<()>();
                let job = tenant
                    .submit(move |_| {
                        let _ = running_tx.send(());
                        let _ = hold.recv_timeout(HANG_GUARD);
                    })
                    .expect("a slot is free");
                running
                    .recv_timeout(HANG_GUARD)
                    .expect("the other worker runs the job");
                (delivery, finish, job)
            });
            let (probe, dropped) = DropProbe::new();
            let (running_tx, running) = mpsc::channel();
            let (go, wait) = mpsc::channel::<()>();
            let resumed = parked.resume_parking(move |(), _| {
                let _ = running_tx.send(());
                let _ = wait.recv_timeout(HANG_GUARD);
                Staging::<_, ()>::Park(probe)
            });
            let before = if waiting {
                tenant.shared.lock().resumed.len()
            } else {
                running
                    .recv_timeout(HANG_GUARD)
                    .expect("the resumed work runs");
                0
            };
            let mut changes = test_support::lane_changes(&tenant);
            let (joined_tx, joined) = mpsc::channel();
            let dropping = std::thread::spawn(move || {
                drop(lane);
                let _ = joined_tx.send(());
            });
            within(async {
                while !tenant.shared.lock().shutdown {
                    changes
                        .changed()
                        .await
                        .expect("the lane announces its shutdown");
                }
            })
            .expect("the lane begins its shutdown");
            let other = busy.map(|(delivery, finish, job)| {
                delivery.send(()).unwrap();
                finish.send(()).unwrap();
                job
            });
            go.send(()).unwrap();
            joined
                .recv_timeout(HANG_GUARD)
                .expect("the lane's drop joins its workers");
            dropping.join().unwrap();
            seen.push((
                waiting,
                before,
                without_value(block_on(resumed.outcome())),
                dropped.try_recv().map(|name| is_worker(&name)),
                test_support::lane_counts(&tenant),
                other.map(BulkJob::wait),
            ));
        }
        assert_eq!(
            seen,
            vec![
                (
                    true,
                    1,
                    BulkOutcome::Cancelled,
                    Ok(true),
                    (0, 0),
                    Some(BulkOutcome::Cancelled)
                ),
                (false, 0, BulkOutcome::Cancelled, Ok(true), (0, 0), None),
            ],
            "(waiting for a worker at the shutdown, the resumed work waiting then, its \
             outcome, what it parked dropped on a worker, the lane, the other job's outcome)"
        );
    }

    #[test]
    fn bulk_work_never_reaches_the_ambient_blocking_pool() {
        // Only the production half, up to the first module-level item kept
        // for tests: this test's own assertion text mentions the pool it
        // forbids, so scanning the whole file matches itself.
        let production = include_str!("bulk_transfer.rs")
            .split("\n#[cfg(test)]")
            .next()
            .expect("module source has a production half");
        assert!(
            production.contains("fn worker_main"),
            "the production half must be what was scanned"
        );
        assert!(
            !production.contains("spawn_blocking"),
            "bulk jobs must run on the lane's own threads, not tokio's blocking pool"
        );
        assert!(
            production.contains("std::thread::Builder::new()"),
            "the lane owns dedicated OS threads"
        );
    }
}

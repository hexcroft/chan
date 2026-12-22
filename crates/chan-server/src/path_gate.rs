//! The tenant's path gate: one per tenant, shared by the document and drawing
//! registries and the routes, so every registered path operation is admitted
//! in one order.
//!
//! A gate owns the tenant's tree lock, the exact per-path keys
//! ([`PathLocks`]), the fences ([`Fences`], component-prefix claims) and its
//! life. A caller names its operation ([`Op`]) and the gate, not the caller,
//! picks how it is admitted: every operation here is admitted shared. The gate
//! takes, in this order, the tree lock, each key in sorted unique order, a
//! check that no fence covers a key, the caller's own fence step (a history
//! pin or a prefix claim, taken without waiting) and a check of its life. The
//! whole order of a path operation is then: a snapshot of the workspace cell,
//! taken without waiting and released; the tree; the sorted keys; fences and
//! pins; a session's `io_lock`; a document's record slot or a drawing's record
//! lock; lineage I/O; the registry map; the session state. An attached push
//! takes the slot and the state only, never the tree.
//!
//! An admission has one deadline: [`ADMISSION_WAIT`] from its start, or the
//! caller's earlier cutoff where a route owes its answer within a budget. The
//! waits for the tree and for the keys end at it. Contention at a fence or at
//! the caller's fence step lets go of everything held, the fence step's take,
//! the keys, then the tree, and tries again on a [`RETRY_PACE`] cadence of the
//! monotonic clock, never at or after the deadline. An admission that reaches
//! its deadline holds nothing and answers [`Busy`]: HTTP 503 `path_busy` with
//! `Retry-After: 1`, a socket's hello, a `path-busy` error frame and a 1008
//! close, and a watcher reconcile keeps its debt for its next event or tick.
//!
//! A new gate is closed: an ordinary admission answers busy at once until
//! [`PathGate::enable`], which the tenant calls once the records a previous
//! process left are loaded. The load of those records admits through a closed
//! gate. The gate's life carries a generation, which each lease records.
//!
//! In tests every admission checks the operation it runs for. A top-level
//! operation ([`top_level`]) counts the leases it holds, and a task it spawns
//! to own part of its work takes the same count with it ([`carry`]). An
//! admission with no count to check fails, and so does one whose operation
//! already holds a lease, at its start or when it acquires: an operation that
//! waits for the gate while it holds a lease can wait for itself. A lease
//! counts itself out when it drops, on whatever thread or task drops it.

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::{OwnedRwLockReadGuard, RwLock};
use tokio::time::{Instant, MissedTickBehavior};

use crate::path_locks::{PathGuard, PathLocks};

/// How long one admission may wait, its contention retries included.
pub(crate) const ADMISSION_WAIT: Duration = Duration::from_secs(1);

/// How often a contended admission tries again.
const RETRY_PACE: Duration = Duration::from_millis(10);

/// What an admission is for. The gate admits each one shared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    /// A document's or a drawing's attach: the session's build from the disk.
    Attach,
    /// A read of a path: its live view, or a cold read of the disk.
    Read,
    /// A whole-file write, through a session or on the disk path, and the
    /// lookup of the session it goes through.
    Write,
    /// An upload's admission to its path.
    Upload,
    /// A create of a file or a folder.
    Create,
    /// A delete.
    Delete,
    /// A move.
    Move,
    /// A batch copy or move.
    Transfer,
    /// The resolution of a session's conflict.
    Resolve,
    /// The watcher's reconcile of a removed session whose file is back.
    Reconcile,
    /// The reaper's look at a detached session.
    Reap,
    /// The load of the records a previous process left, at the tenant's start
    /// and at each fill of its workspace cell.
    Recover,
}

impl Op {
    /// Whether the operation admits through a closed gate: the records are
    /// loaded before the gate opens.
    fn lifecycle(self) -> bool {
        matches!(self, Self::Recover)
    }
}

/// An admission that reached its deadline, or met a closed gate, before it
/// held everything. It holds nothing and applied nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Busy;

impl fmt::Display for Busy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("path busy")
    }
}

impl std::error::Error for Busy {}

/// Why an admission with a fallible plan or fence step did not admit.
#[derive(Debug)]
pub(crate) enum Refused<E> {
    /// [`Busy`].
    Busy,
    /// The plan or the fence step failed; nothing is held.
    Failed(E),
}

/// Whether `path` is `prefix` or lies under it at a component boundary. The
/// empty prefix covers every path.
pub(crate) fn under(path: &str, prefix: &str) -> bool {
    prefix.is_empty()
        || path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The tenant's raised fences: component-prefix claims, each covering its
/// prefix and every path under it, present or absent. No admission enters a
/// covered path. A leaf lock, never held across an await; where the history
/// index's state lock is held too, that one is taken first.
#[derive(Debug, Default)]
pub(crate) struct Fences {
    prefixes: Mutex<BTreeSet<String>>,
}

impl Fences {
    fn raised(&self) -> MutexGuard<'_, BTreeSet<String>> {
        self.prefixes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a raised fence covers `path`.
    pub(crate) fn covers(&self, path: &str) -> bool {
        self.raised().iter().any(|prefix| under(path, prefix))
    }

    /// Whether no fence is raised.
    pub(crate) fn is_empty(&self) -> bool {
        self.raised().is_empty()
    }

    /// Raise a fence at each of `prefixes`, unless a raised fence covers one
    /// of them or lies under one: then raise none.
    pub(crate) fn try_raise(&self, prefixes: &[String]) -> bool {
        let mut raised = self.raised();
        if prefixes.iter().any(|prefix| {
            raised
                .iter()
                .any(|fence| under(prefix, fence) || under(fence, prefix))
        }) {
            return false;
        }
        raised.extend(prefixes.iter().cloned());
        true
    }

    /// Lower the fences at `prefixes`.
    pub(crate) fn lower(&self, prefixes: &[String]) {
        let mut raised = self.raised();
        for prefix in prefixes {
            raised.remove(prefix);
        }
    }
}

/// The gate's life: closed until enabled, and the generation each lease
/// records.
#[derive(Debug, Default)]
struct Life {
    generation: u64,
    open: bool,
}

/// One tenant's gate. See the module doc.
pub(crate) struct PathGate {
    tree: Arc<RwLock<()>>,
    keys: Arc<PathLocks>,
    fences: Arc<Fences>,
    life: Mutex<Life>,
    /// How many attempts the gate's admissions have made.
    #[cfg(test)]
    attempts: std::sync::atomic::AtomicUsize,
}

impl PathGate {
    /// A closed gate: ordinary admissions answer busy until [`Self::enable`].
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            tree: Arc::default(),
            keys: Arc::default(),
            fences: Arc::default(),
            life: Mutex::default(),
            #[cfg(test)]
            attempts: Default::default(),
        })
    }

    /// Open the gate to ordinary admissions.
    pub(crate) fn enable(&self) {
        self.life().open = true;
    }

    /// The tenant's fences, which the history index raises its claims in.
    pub(crate) fn fences(&self) -> &Arc<Fences> {
        &self.fences
    }

    fn life(&self) -> MutexGuard<'_, Life> {
        self.life.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The generation `op` is admitted in, or None while the gate is closed
    /// to it.
    fn admitted(&self, op: Op) -> Option<u64> {
        let life = self.life();
        (op.lifecycle() || life.open).then_some(life.generation)
    }

    /// Admit `op` to `keys`.
    pub(crate) async fn admit(
        self: &Arc<Self>,
        op: Op,
        keys: Vec<String>,
        cutoff: Option<Instant>,
    ) -> Result<Lease, Busy> {
        let plan = || Ok::<_, Infallible>(keys.clone());
        match self.enter(op, cutoff, plan, |_| Ok(Some(()))).await {
            Ok((lease, ())) => Ok(lease),
            Err(Refused::Busy) => Err(Busy),
            Err(Refused::Failed(never)) => match never {},
        }
    }

    /// Admit `op` to the keys `plan` names, and with them held take what
    /// `fence` takes: a history pin or a prefix claim, never waiting. `fence`
    /// is given the sorted keys and answers None on contention, or where
    /// what it finds under them differs from the plan; the next attempt runs
    /// `plan` again.
    pub(crate) async fn admit_fenced<T, E>(
        self: &Arc<Self>,
        op: Op,
        cutoff: Option<Instant>,
        plan: impl FnMut() -> Result<Vec<String>, E>,
        fence: impl FnMut(&[String]) -> Result<Option<T>, E>,
    ) -> Result<(Lease, T), Refused<E>> {
        self.enter(op, cutoff, plan, fence).await
    }

    /// Admit `op` to `path` now, or not at all: the reaper's probe. A probe
    /// never waits, so it can close no wait of an operation on itself and
    /// takes no part in the tests' count of leases.
    pub(crate) fn try_admit(self: &Arc<Self>, op: Op, path: &str) -> Option<Lease> {
        let generation = self.admitted(op)?;
        let tree = Arc::clone(&self.tree).try_read_owned().ok()?;
        let key = self.keys.try_lock(path)?;
        if self.fences.covers(path) {
            return None;
        }
        Some(Lease {
            _keys: vec![key],
            _tree: tree,
            gate: Arc::clone(self),
            op,
            generation,
            #[cfg(test)]
            _held: None,
        })
    }

    async fn enter<T, E>(
        self: &Arc<Self>,
        op: Op,
        cutoff: Option<Instant>,
        mut plan: impl FnMut() -> Result<Vec<String>, E>,
        mut fence: impl FnMut(&[String]) -> Result<Option<T>, E>,
    ) -> Result<(Lease, T), Refused<E>> {
        #[cfg(test)]
        let depth = detector::entering(op);
        let start = Instant::now();
        let deadline = cutoff.map_or(start + ADMISSION_WAIT, |cutoff| {
            cutoff.min(start + ADMISSION_WAIT)
        });
        if self.admitted(op).is_none() {
            return Err(Refused::Busy);
        }
        let mut pace = tokio::time::interval_at(start + RETRY_PACE, RETRY_PACE);
        pace.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            #[cfg(test)]
            self.attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut keys = plan().map_err(Refused::Failed)?;
            keys.sort_unstable();
            keys.dedup();
            let tree = tokio::time::timeout_at(deadline, Arc::clone(&self.tree).read_owned())
                .await
                .map_err(|_| Refused::Busy)?;
            let mut held = Vec::with_capacity(keys.len());
            for key in &keys {
                let guard = tokio::time::timeout_at(deadline, self.keys.lock(key))
                    .await
                    .map_err(|_| Refused::Busy)?;
                held.push(guard);
            }
            if !keys.iter().any(|key| self.fences.covers(key)) {
                if let Some(taken) = fence(&keys).map_err(Refused::Failed)? {
                    let Some(generation) = self.admitted(op) else {
                        drop(taken);
                        drop(held);
                        drop(tree);
                        return Err(Refused::Busy);
                    };
                    let lease = Lease {
                        _keys: held,
                        _tree: tree,
                        gate: Arc::clone(self),
                        op,
                        generation,
                        #[cfg(test)]
                        _held: Some(detector::Held::acquire(depth, op)),
                    };
                    return Ok((lease, taken));
                }
            }
            drop(held);
            drop(tree);
            let next = tokio::select! {
                biased;
                () = tokio::time::sleep_until(deadline) => None,
                at = pace.tick() => Some(at),
            };
            if next.is_none() || Instant::now() >= deadline {
                return Err(Refused::Busy);
            }
        }
    }
}

#[cfg(test)]
impl PathGate {
    /// An open gate, as a test's registry builds its own.
    pub(crate) fn enabled() -> Arc<Self> {
        let gate = Self::new();
        gate.enable();
        gate
    }

    /// How many attempts the gate's admissions have made.
    pub(crate) fn test_attempts(&self) -> usize {
        self.attempts.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many holders and waiters `path`'s key has now.
    pub(crate) fn test_users(&self, path: &str) -> usize {
        self.keys.users(path)
    }

    /// How many keys have a holder or a waiter now.
    pub(crate) fn test_keys_in_use(&self) -> usize {
        self.keys.len()
    }

    /// `path`'s key, held outside any admission, as a holder that is
    /// between its admission and its release holds it.
    pub(crate) async fn test_hold_key(&self, path: &str) -> PathGuard {
        self.keys.lock(path).await
    }

    /// The tree lock, held as no operation of this gate holds it.
    pub(crate) async fn test_hold_tree(&self) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        Arc::clone(&self.tree).write_owned().await
    }

    /// Whether the tree lock is free of every holder now.
    pub(crate) fn test_tree_free(&self) -> bool {
        self.tree.try_write().is_ok()
    }
}

/// What an admission holds: the tree lock shared and its keys, until it
/// drops. The keys go first, then the tree.
#[must_use]
pub(crate) struct Lease {
    _keys: Vec<PathGuard>,
    _tree: OwnedRwLockReadGuard<()>,
    gate: Arc<PathGate>,
    op: Op,
    generation: u64,
    #[cfg(test)]
    _held: Option<detector::Held>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        debug_assert_eq!(
            self.gate.life().generation,
            self.generation,
            "a {:?} lease outlived the generation that admitted it",
            self.op
        );
    }
}

#[cfg(test)]
impl Lease {
    /// What the lease was admitted for.
    pub(crate) fn op(&self) -> Op {
        self.op
    }

    /// The keys the lease holds, in the order it took them.
    pub(crate) fn keys(&self) -> Vec<&str> {
        self._keys.iter().map(PathGuard::path).collect()
    }

    /// The generation the lease was admitted in.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
}

/// Run `operation` as a top-level operation: an HTTP request, a socket after
/// its upgrade, a flusher tick, a reconciler event, a load of records, a
/// control request. In tests it counts the leases the operation holds;
/// outside tests it is `operation` itself.
pub(crate) fn top_level<F: Future>(operation: F) -> impl Future<Output = F::Output> {
    #[cfg(test)]
    let operation = detector::SCOPE.scope(Default::default(), operation);
    operation
}

/// Run `owner`, a task the current operation spawns to own part of its work,
/// as part of that operation: in tests it takes the operation's count of
/// leases with it, and a task with no operation to carry fails here.
pub(crate) fn carry<F: Future>(owner: F) -> impl Future<Output = F::Output> {
    #[cfg(test)]
    let owner = detector::SCOPE.scope(
        detector::current().expect("path_gate::carry with no operation to carry"),
        owner,
    );
    owner
}

/// [`carry`], for a helper that spawns work both for operations that reach
/// the gate and for ones that do not: with no operation to carry, the task
/// runs with none, and an admission it makes fails.
pub(crate) fn carry_if_scoped<F: Future>(owner: F) -> impl Future<Output = F::Output> {
    #[cfg(test)]
    let owner = match detector::current() {
        Some(depth) => futures::future::Either::Left(detector::SCOPE.scope(depth, owner)),
        None => futures::future::Either::Right(owner),
    };
    owner
}

/// Run `operation`, a registry entry that tests also call from a bare test
/// body, in the current operation. In tests a bare test body, which no task
/// owns, is a top-level operation of its own, and a task with no operation
/// fails as an admission with none does; outside tests it is `operation`
/// itself.
pub(crate) fn entry<F: Future>(operation: F) -> impl Future<Output = F::Output> {
    #[cfg(test)]
    let operation = detector::SCOPE.scope(detector::entered(), operation);
    operation
}

/// The tests' count of the leases an operation holds.
#[cfg(test)]
mod detector {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::Op;

    tokio::task_local! {
        /// How many leases the operation this task runs for holds.
        pub(super) static SCOPE: Arc<AtomicUsize>;
    }

    pub(super) fn current() -> Option<Arc<AtomicUsize>> {
        SCOPE.try_with(Arc::clone).ok()
    }

    /// The operation's count, checked before an admission's first await.
    pub(super) fn entering(op: Op) -> Arc<AtomicUsize> {
        let Some(depth) = current() else {
            panic!(
                "a {op:?} admission ran with no operation scope: its entry needs \
                 path_gate::top_level and its spawn path_gate::carry"
            );
        };
        assert_eq!(
            depth.load(Ordering::SeqCst),
            0,
            "nested path gate admission: a {op:?} admission in an operation that holds a lease"
        );
        depth
    }

    /// The count a registry entry runs in: its caller's, or a fresh one for a
    /// bare test body, the root future a test's runtime drives, which no task
    /// owns. A task with no count is missing its instrumentation.
    pub(super) fn entered() -> Arc<AtomicUsize> {
        if let Some(depth) = current() {
            return depth;
        }
        if tokio::task::try_id().is_some() {
            panic!(
                "a registry entry ran with no operation scope: its entry needs \
                 path_gate::top_level and its spawn path_gate::carry"
            );
        }
        Arc::default()
    }

    /// One lease counted in its operation's count, counted out once when it
    /// drops, wherever that is.
    pub(super) struct Held(Arc<AtomicUsize>);

    impl Held {
        pub(super) fn acquire(depth: Arc<AtomicUsize>, op: Op) -> Self {
            let before = depth.fetch_add(1, Ordering::SeqCst);
            let held = Self(depth);
            assert_eq!(
                before, 0,
                "nested path gate admission: a {op:?} admission acquired while its operation \
                 took another lease"
            );
            held
        }
    }

    impl Drop for Held {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn keys(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    /// Yield until `path`'s key has `count` holders and waiters, failing
    /// where it never comes to have them.
    async fn until_users(gate: &PathGate, path: &str, count: usize) {
        for _ in 0..10_000 {
            if gate.test_users(path) >= count {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("{path} never had {count} holders and waiters");
    }

    /// Admissions on disjoint keys hold together; one key admits one holder
    /// at a time, the next once the first lets go. A lease holds the tree
    /// shared until it drops.
    #[tokio::test(start_paused = true)]
    async fn disjoint_keys_admit_together_and_one_key_admits_one_holder() {
        let gate = PathGate::enabled();
        let a = top_level(gate.admit(Op::Write, keys(&["a.md"]), None))
            .await
            .expect("a free key admits");
        let b = top_level(gate.admit(Op::Write, keys(&["b.md"]), None))
            .await
            .expect("a disjoint key admits beside it");
        assert_eq!((a.keys(), b.keys()), (vec!["a.md"], vec!["b.md"]));
        assert!(!gate.test_tree_free(), "a lease holds the tree");

        let waiter = tokio::spawn(top_level({
            let gate = Arc::clone(&gate);
            async move { gate.admit(Op::Read, keys(&["a.md"]), None).await }
        }));
        until_users(&gate, "a.md", 2).await;
        assert!(!waiter.is_finished(), "a held key admits no second holder");
        drop(a);
        let second = waiter.await.unwrap().expect("the waiter takes the key");
        assert_eq!((second.op(), second.keys()), (Op::Read, vec!["a.md"]));
        drop((second, b));
        assert!(gate.test_tree_free(), "the tree goes with the last lease");
        assert_eq!(gate.test_keys_in_use(), 0);
    }

    /// Two admissions given the same keys in opposite orders both take them
    /// in sorted order: whichever goes first takes both, and the other
    /// follows, every time.
    #[tokio::test(start_paused = true)]
    async fn keys_given_in_opposite_orders_are_taken_in_one_order() {
        let gate = PathGate::enabled();
        for pass in 0..16 {
            // The first admission waits at `a.md`; the second comes behind it.
            let held = gate.test_hold_key("a.md").await;
            let admit = |given: Vec<String>| {
                let gate = Arc::clone(&gate);
                tokio::spawn(top_level(async move {
                    gate.admit(Op::Move, given, None).await.map(drop)
                }))
            };
            let first = admit(keys(&["a.md", "b.md"]));
            until_users(&gate, "a.md", 2).await;
            let second = admit(keys(&["b.md", "a.md"]));
            until_users(&gate, "a.md", 3).await;
            drop(held);
            let (first, second) = (first.await.unwrap(), second.await.unwrap());
            assert_eq!(
                (first, second),
                (Ok(()), Ok(())),
                "pass {pass}: both admissions complete"
            );
            assert_eq!(gate.test_keys_in_use(), 0);
        }
    }

    /// A key held past the deadline ends the admission at the deadline with
    /// nothing held: neither the earlier key it took nor the tree.
    #[tokio::test(start_paused = true)]
    async fn a_key_held_past_the_deadline_answers_busy_and_leaves_nothing() {
        let gate = PathGate::enabled();
        let held = gate.test_hold_key("b.md").await;
        let start = Instant::now();
        let answer = tokio::time::timeout(
            ADMISSION_WAIT * 5,
            top_level(gate.admit(Op::Write, keys(&["b.md", "a.md"]), None)),
        )
        .await
        .expect("the admission ends at its own deadline");
        assert!(matches!(answer, Err(Busy)), "a held key answers busy");
        assert_eq!(start.elapsed(), ADMISSION_WAIT);
        assert_eq!(gate.test_users("a.md"), 0, "the key taken first goes");
        assert!(gate.test_tree_free(), "the tree goes");
        drop(held);
        assert_eq!(gate.test_keys_in_use(), 0, "no key outlives its holders");
    }

    /// The tree is taken before any key: an admission that cannot share it
    /// answers busy at its deadline.
    #[tokio::test(start_paused = true)]
    async fn an_admission_waits_for_the_tree_until_its_deadline() {
        let gate = PathGate::enabled();
        let tree = gate.test_hold_tree().await;
        let start = Instant::now();
        let answer = top_level(gate.admit(Op::Write, keys(&["a.md"]), None)).await;
        assert!(matches!(answer, Err(Busy)), "a held tree answers busy");
        assert_eq!(start.elapsed(), ADMISSION_WAIT);
        assert_eq!(
            gate.test_keys_in_use(),
            0,
            "no key is taken before the tree"
        );
        drop(tree);
        assert!(top_level(gate.admit(Op::Write, keys(&["a.md"]), None))
            .await
            .is_ok());
    }

    /// A fence over a key refuses the admission on each attempt, paced on
    /// the retry cadence until the deadline: at least two attempts and at
    /// most one per tick. A caller's earlier cutoff ends it at the cutoff,
    /// and a lowered fence admits.
    #[tokio::test(start_paused = true)]
    async fn a_fence_over_a_key_refuses_on_a_paced_retry_until_the_deadline() {
        let gate = PathGate::enabled();
        assert!(gate.fences().try_raise(&keys(&["notes"])));
        let attempts = AtomicUsize::new(0);
        let plan = || {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
            assert!(attempt <= 101, "attempt {attempt}: the retry is not paced");
            Ok::<_, Infallible>(keys(&["notes/a.md"]))
        };
        let start = Instant::now();
        let answer = top_level(gate.admit_fenced(Op::Read, None, plan, |_| Ok(Some(())))).await;
        assert!(
            matches!(answer, Err(Refused::Busy)),
            "a fenced key answers busy"
        );
        assert_eq!(start.elapsed(), ADMISSION_WAIT);
        let made = attempts.load(Ordering::SeqCst);
        assert!((2..=101).contains(&made), "{made} attempts in a second");
        assert_eq!(gate.test_keys_in_use(), 0);
        assert!(gate.test_tree_free());

        let start = Instant::now();
        let cutoff = start + Duration::from_millis(250);
        let answer = top_level(gate.admit(Op::Read, keys(&["notes/b.md"]), Some(cutoff))).await;
        assert!(matches!(answer, Err(Busy)));
        assert_eq!(
            start.elapsed(),
            Duration::from_millis(250),
            "the cutoff ends it"
        );

        gate.fences().lower(&keys(&["notes"]));
        assert!(top_level(gate.admit(Op::Read, keys(&["notes/a.md"]), None))
            .await
            .is_ok());
    }

    /// A closed gate answers an ordinary admission busy at once and admits
    /// recovery; once enabled it admits ordinary work, the reaper's probe
    /// included, in the gate's generation.
    #[tokio::test(start_paused = true)]
    async fn a_closed_gate_admits_recovery_alone_until_it_is_enabled() {
        let gate = PathGate::new();
        let start = Instant::now();
        let answer = top_level(gate.admit(Op::Attach, keys(&["a.md"]), None)).await;
        assert!(matches!(answer, Err(Busy)), "a closed gate refuses");
        assert_eq!(start.elapsed(), Duration::ZERO, "at once");
        assert!(gate.try_admit(Op::Reap, "a.md").is_none());
        let lease = top_level(gate.admit(Op::Recover, keys(&["a.md"]), None))
            .await
            .expect("recovery admits through a closed gate");
        assert_eq!(
            (lease.op(), lease.keys(), lease.generation()),
            (Op::Recover, vec!["a.md"], 0)
        );
        drop(lease);

        gate.enable();
        assert!(top_level(gate.admit(Op::Attach, keys(&["a.md"]), None))
            .await
            .is_ok());
        assert!(gate.try_admit(Op::Reap, "a.md").is_some());
    }

    /// An admission outside any operation's scope is missing its
    /// instrumentation.
    #[tokio::test]
    #[should_panic(expected = "admission ran with no operation scope")]
    async fn an_admission_with_no_operation_scope_fails() {
        let gate = PathGate::enabled();
        let _ = gate.admit(Op::Read, keys(&["a.md"]), None).await;
    }

    /// A registry entry is an operation of its own only for a bare test body:
    /// the same call from a spawned task with no operation fails as an
    /// admission with none does.
    #[tokio::test]
    async fn a_registry_entry_opens_an_operation_only_for_a_bare_test_body() {
        let registry = Arc::new(crate::doc_sessions::DocRegistry::new());
        assert!(
            registry.http_read("a.md").await.is_ok(),
            "a bare test body is an operation of its own"
        );
        let spawned = tokio::spawn({
            let registry = Arc::clone(&registry);
            async move { registry.http_read("a.md").await.map(drop) }
        });
        let failed = spawned
            .await
            .expect_err("a spawned task with no operation fails");
        assert!(
            panic_text(failed).contains("ran with no operation scope"),
            "fails as an admission with no operation does"
        );
    }

    /// An operation that holds a lease and is admitted again fails at once,
    /// before it can wait for its own key.
    #[tokio::test(start_paused = true)]
    #[should_panic(expected = "admission in an operation that holds a lease")]
    async fn a_nested_admission_in_one_operation_fails() {
        let gate = PathGate::enabled();
        top_level(async {
            let _held = gate.admit(Op::Write, keys(&["a.md"]), None).await;
            let _ = gate.admit(Op::Read, keys(&["a.md"]), None).await;
        })
        .await;
    }

    /// The message of a task's panic.
    fn panic_text(error: tokio::task::JoinError) -> String {
        let panic = error.into_panic();
        panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
            .unwrap_or_default()
    }

    /// A task carried by an operation that holds a lease fails at its
    /// admission's start; one that began before the operation took a lease
    /// fails when it acquires.
    #[tokio::test(start_paused = true)]
    async fn a_carried_owner_admitted_beside_its_operations_lease_fails() {
        let gate = PathGate::enabled();
        top_level(async {
            let held = gate.admit(Op::Write, keys(&["a.md"]), None).await;
            let owner = tokio::spawn(carry({
                let gate = Arc::clone(&gate);
                async move { gate.admit(Op::Read, keys(&["b.md"]), None).await.map(drop) }
            }));
            let failed = owner.await.expect_err("the carried admission fails");
            assert!(
                panic_text(failed).contains("admission in an operation that holds a lease"),
                "fails at its start"
            );
            drop(held);
        })
        .await;

        let key = gate.test_hold_key("c.md").await;
        top_level(async {
            let owner = tokio::spawn(carry({
                let gate = Arc::clone(&gate);
                async move { gate.admit(Op::Read, keys(&["c.md"]), None).await.map(drop) }
            }));
            until_users(&gate, "c.md", 2).await;
            let held = gate.admit(Op::Write, keys(&["d.md"]), None).await;
            drop(key);
            let failed = owner.await.expect_err("the carried admission fails");
            assert!(
                panic_text(failed).contains("acquired while its operation took another lease"),
                "fails when it acquires"
            );
            drop(held);
        })
        .await;
    }

    /// A lease counts itself out wherever it drops, a thread of its own
    /// included, and a carried task admitted after its operation let go of
    /// its lease is admitted.
    #[tokio::test(start_paused = true)]
    async fn a_lease_dropped_off_its_task_counts_out_of_its_operation() {
        let gate = PathGate::enabled();
        top_level(async {
            let lease = gate
                .admit(Op::Write, keys(&["a.md"]), None)
                .await
                .expect("admitted");
            std::thread::spawn(move || drop(lease)).join().unwrap();
            let again = gate.admit(Op::Write, keys(&["a.md"]), None).await;
            assert!(again.is_ok(), "the operation holds no lease once it drops");

            let (go, went) = tokio::sync::oneshot::channel::<()>();
            let owner = tokio::spawn(carry({
                let gate = Arc::clone(&gate);
                async move {
                    let _ = went.await;
                    gate.admit(Op::Read, keys(&["b.md"]), None).await.map(drop)
                }
            }));
            drop(again);
            go.send(()).unwrap();
            assert_eq!(owner.await.unwrap(), Ok(()));
        })
        .await;
    }
}

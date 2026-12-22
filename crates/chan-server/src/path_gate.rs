//! The tenant's path gate: one per tenant, shared by the document and drawing
//! registries and the routes, so every registered path operation is admitted
//! in one order.
//!
//! A gate owns the tenant's tree lock, the exact per-path keys
//! ([`PathLocks`]), the fences ([`Fences`], component-prefix claims) and its
//! life. A caller names its operation ([`Op`]) and the gate, not the caller,
//! picks how it is admitted: every operation on paths is admitted shared, and
//! the one exclusive admission, the root fence ([`PathGate::fence`]), takes
//! no key. A shared admission takes, in this order, the tree lock, a check
//! of its life, each key in sorted unique order, a check that no fence covers
//! a key, the caller's own fence step (a history pin or a prefix claim, taken
//! without waiting) and a second check of its life. The whole order of a
//! path operation is then: a snapshot of the workspace cell, taken without
//! waiting and released; the tree; the sorted keys; fences and pins; a
//! session's `io_lock`; a document's record slot or a drawing's record lock;
//! lineage I/O; the registry map; the session state. An attached push takes
//! the slot and the state only, never the tree.
//!
//! An admission has one deadline: [`ADMISSION_WAIT`] from its start, or the
//! caller's earlier cutoff where a route owes its answer within a budget. The
//! waits for the tree and for the keys end at it, and a deadline not in the
//! future at the admission's start, a cutoff already passed, answers [`Busy`]
//! before any attempt. Contention at a fence or at the caller's fence step
//! lets go of everything held, the fence step's take, the keys, then the
//! tree, and tries again on a [`RETRY_PACE`] cadence of the monotonic clock,
//! never at or after the deadline. An admission that reaches
//! its deadline holds nothing and answers [`Busy`]: HTTP 503 `path_busy` with
//! `Retry-After: 1`, a socket's hello, a `path-busy` error frame and a 1008
//! close, and a watcher reconcile keeps its debt for its next event or tick.
//! The flusher's tick tries each path without waiting ([`PathGate::try_admit`])
//! and leaves a busy one, its debt kept, to its next tick.
//!
//! An admission plans its keys at each attempt, and its plan may change once
//! between attempts: each attempt's sorted keys are compared with the
//! attempt's before, the first that differs is its one replan, and a second
//! that differs answers [`Busy`] at once, before it takes the tree. An
//! attempt whose plan is the one before's, met by contention at a key, a
//! fence or its fence step, tries again on the pace until the deadline.
//!
//! A mutation of a set of prefixes (a create, a delete, a move, a transfer)
//! is admitted in one order ([`PathGate::admit_mutation`]). It plans from its
//! inventory, the sorted paths it must hold: the prefixes, any paths it
//! holds by their exact keys alone beside them (a create's folders, the
//! root's key [`ROOT_KEY`] among them), and every indexed history and live
//! document and drawing at or under the prefixes. With the tree and those
//! keys held and no fence over them, it takes the inventory again and
//! requires it equal, claims the prefixes without waiting, which raises
//! their fences, takes the inventory a third time and requires it equal, and
//! checks its life. A difference or a refused claim lets go of everything,
//! the claim first, for the next attempt; an inventory or a claim that fails
//! is the admission's failure, with nothing held. The tenant composes the
//! inventory and the claim from its registries
//! ([`crate::state::AppState::admit_mutation`]); the gate knows neither.
//!
//! Work on a session's path holds a lease that covers the path from before
//! the session's `io_lock` to the end of its I/O, and comes by it one of two
//! ways: admitted for the work, or under a lease its caller holds, which is
//! verified to be this gate's and to hold the path's key
//! ([`Lease::covering`]) and is never admitted again. A share of the lease
//! goes with the session's io guard ([`Covered`]) into the task or the
//! blocking job that owns the I/O, so the key is held until the I/O ends,
//! whoever dropped the caller meanwhile.
//!
//! A new gate is closed: an ordinary admission answers busy at once until
//! [`PathGate::enable`], which the tenant calls once the records a previous
//! process left are loaded. Lifecycle work (the load of those records, and the
//! closes, record passes and flushes of a reset, an import, a hold on the
//! editors or a shutdown) admits through a closed gate. The gate's life
//! carries a generation: an admission records the one it began in and is
//! refused if the generation changed by the time it holds the tree, before
//! it takes a key or runs its fence step, and is judged again once it holds
//! everything. A storage reset or a metadata import fences a generation with
//! two brief root fences: the first closes the gate and begins a new
//! generation, the second, once the cell is filled again, opens it.
//!
//! In tests every admission checks the operation it runs for. A top-level
//! operation ([`top_level`]) counts the leases it holds, and a task it spawns
//! to own part of its work takes the same count with it ([`carry`]). An
//! admission with no count to check fails, one that never waits
//! ([`PathGate::try_admit`]) included. An admission that waits fails where
//! its operation already holds a lease, one taken without waiting included,
//! at its start or when it acquires: an operation that waits for the gate
//! while it holds a lease can wait for itself. One that never waits cannot,
//! and counts its lease in beside the operation's others. A lease counts
//! itself out when its last share drops, on whatever thread or task drops
//! it.

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
use tokio::time::{Instant, MissedTickBehavior};

use crate::path_locks::{PathGuard, PathLocks};

/// How long one admission may wait, its contention retries included.
pub(crate) const ADMISSION_WAIT: Duration = Duration::from_secs(1);

/// How often a contended admission tries again.
const RETRY_PACE: Duration = Duration::from_millis(10);

/// What an admission is for. The gate admits each one shared; the root fence
/// ([`PathGate::fence`]) is an admission of its own.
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
    /// A session's flush, its settle of a standing intent or its record
    /// step: the flusher's tick, or a flush asked for directly.
    Flush,
    /// The watcher's reconcile of a session: a live session's look at its
    /// file, or a removed session's whose file is back.
    Reconcile,
    /// The reaper's look at a detached session.
    Reap,
    /// The load of the records a previous process left, at the tenant's start
    /// and at each fill of its workspace cell.
    Recover,
    /// A session's part in a close of the editors: a reset's, an import's, a
    /// hold's or a shutdown's record pass, flush pass or close.
    Close,
}

impl Op {
    /// Whether the operation admits through a closed gate: the records are
    /// loaded before the gate opens, and a close runs while it is closed.
    fn lifecycle(self) -> bool {
        matches!(self, Self::Recover | Self::Close)
    }
}

/// An admission that reached its deadline, or met a closed gate or a new
/// generation, before it held everything. It holds nothing and applied
/// nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Busy;

impl fmt::Display for Busy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("path busy")
    }
}

impl std::error::Error for Busy {}

/// A lease handed to work on a path it does not cover: another tenant's, or
/// one without the path's key ([`Lease::covering`]). The work is refused
/// before it takes anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Uncovered;

impl fmt::Display for Uncovered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the lease held does not cover the path")
    }
}

impl std::error::Error for Uncovered {}

/// Why an admission with a fallible plan or fence step did not admit.
#[derive(Debug)]
pub(crate) enum Refused<E> {
    /// [`Busy`].
    Busy,
    /// The plan or the fence step failed; nothing is held.
    Failed(E),
}

/// What a mutation's admission hands back ([`PathGate::admit_mutation`]): its
/// claim, the inventory whose keys it holds, and its lease. The claim goes
/// first when it drops, then the keys and the tree.
#[must_use]
pub(crate) struct Mutation<C> {
    pub(crate) claim: C,
    /// The inventory, sorted: the keys the lease holds.
    pub(crate) keys: Vec<String>,
    pub(crate) lease: Lease,
}

/// `keys` in sorted unique order, the order an admission takes them in.
fn sorted(mut keys: Vec<String>) -> Vec<String> {
    keys.sort_unstable();
    keys.dedup();
    keys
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

/// The key of the workspace root, the empty path: the key a create holds
/// for the root where it creates there. An exact key only, never a claim
/// prefix and never a prefix a session registry is asked about: [`under`]
/// puts every path under the empty prefix, so a claim at it would fence the
/// whole tree and an inventory at it would name every history, while the
/// registries' lookups at or under a path put no path under it.
pub(crate) const ROOT_KEY: &str = "";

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

/// The gate's life: closed until enabled and while a reset or an import
/// fences its swap, and the generation each admission is made in.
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

    /// The deadline of an admission that starts at `start`.
    fn deadline(start: Instant, cutoff: Option<Instant>) -> Instant {
        cutoff.map_or(start + ADMISSION_WAIT, |cutoff| {
            cutoff.min(start + ADMISSION_WAIT)
        })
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

    /// Admit `op` to a mutation of a set of prefixes, in the order the module
    /// doc gives: `inventory` names the paths the mutation must hold, and
    /// `claim`, given them sorted, claims the prefixes over exactly those
    /// paths without waiting, answering None where a claim stands in its way.
    /// The admission plans from the inventory; with the tree and its keys
    /// held and no fence over them it takes the inventory again, claims, and
    /// takes the inventory a third time, and holds only where both equal its
    /// plan. Otherwise it lets the claim go, then the keys and the tree, and
    /// the next attempt plans again ([`Self::enter`]). An inventory or a
    /// claim that fails is [`Refused::Failed`], with nothing held.
    pub(crate) async fn admit_mutation<C, E>(
        self: &Arc<Self>,
        op: Op,
        cutoff: Option<Instant>,
        inventory: impl Fn() -> Result<Vec<String>, E>,
        mut claim: impl FnMut(&[String]) -> Result<Option<C>, E>,
    ) -> Result<Mutation<C>, Refused<E>> {
        let unchanged = |keys: &[String]| inventory().map(|again| sorted(again) == keys);
        let fence = |keys: &[String]| -> Result<Option<(C, Vec<String>)>, E> {
            // Under the keys, before the claim: a path added or gone since
            // the plan is planned again.
            if !unchanged(keys)? {
                return Ok(None);
            }
            let Some(claimed) = claim(keys)? else {
                return Ok(None);
            };
            // After the claim: one added or gone meanwhile lets the claim go
            // before the keys.
            if !unchanged(keys)? {
                drop(claimed);
                return Ok(None);
            }
            Ok(Some((claimed, keys.to_vec())))
        };
        let (lease, (claim, keys)) = self.enter(op, cutoff, &inventory, fence).await?;
        Ok(Mutation { claim, keys, lease })
    }

    /// Admit `op` to `path` now, or not at all: the reaper's probe and the
    /// flusher's tick. The tree is taken before the gate's life is judged:
    /// while it is held shared no root fence changes the life, so the lease
    /// holds in the generation it was judged in. Its lease counts in its
    /// operation as any lease does, beside the operation's other leases,
    /// since an admission that never waits cannot wait for its own operation.
    pub(crate) fn try_admit(self: &Arc<Self>, op: Op, path: &str) -> Option<Lease> {
        #[cfg(test)]
        let depth = detector::scoped(op);
        let tree = Arc::clone(&self.tree).try_read_owned().ok()?;
        #[cfg_attr(not(test), allow(unused_variables))]
        let generation = self.admitted(op)?;
        let key = self.keys.try_lock(path)?;
        if self.fences.covers(path) {
            return None;
        }
        Some(Lease(Arc::new(Holding {
            _guards: vec![key],
            _tree: tree,
            keys: vec![path.to_owned()],
            gate: Arc::clone(self),
            #[cfg(test)]
            op,
            #[cfg(test)]
            generation,
            #[cfg(test)]
            _held: detector::Held::count_in(depth),
        })))
    }

    /// The root fence, for a reset's or an import's swap of the workspace:
    /// the tree exclusive, with no key. It never queues a writer, which would
    /// hold back every shared admission behind it: it tries at once, then
    /// again on the [`RETRY_PACE`] cadence of the monotonic clock, ticks it
    /// missed skipped, strictly before its deadline ([`ADMISSION_WAIT`], or
    /// the caller's earlier `cutoff`), and answers [`Busy`] at it. Meanwhile
    /// shared admissions come and go. It admits whether the gate is open or
    /// closed.
    pub(crate) async fn fence(
        self: &Arc<Self>,
        cutoff: Option<Instant>,
    ) -> Result<RootFence, Busy> {
        #[cfg(test)]
        let depth = detector::entering(detector::Root);
        let start = Instant::now();
        let deadline = Self::deadline(start, cutoff);
        let mut pace = tokio::time::interval_at(start + RETRY_PACE, RETRY_PACE);
        pace.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            #[cfg(test)]
            self.attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Ok(tree) = Arc::clone(&self.tree).try_write_owned() {
                return Ok(RootFence {
                    _tree: tree,
                    gate: Arc::clone(self),
                    #[cfg(test)]
                    _held: detector::Held::acquire(depth, detector::Root),
                });
            }
            let next = tokio::select! {
                biased;
                () = tokio::time::sleep_until(deadline) => None,
                at = pace.tick() => Some(at),
            };
            if next.is_none() || Instant::now() >= deadline {
                return Err(Busy);
            }
        }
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
        let deadline = Self::deadline(start, cutoff);
        // A deadline not in the future admits nothing, though nothing
        // contends: a wait for the tree or a key that ends at it is still
        // polled once, and takes what it finds free.
        if deadline <= start {
            return Err(Refused::Busy);
        }
        let Some(generation) = self.admitted(op) else {
            return Err(Refused::Busy);
        };
        let mut pace = tokio::time::interval_at(start + RETRY_PACE, RETRY_PACE);
        pace.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // The keys the attempt before planned, and whether the plan changed
        // once already.
        let mut last: Option<Vec<String>> = None;
        let mut replanned = false;
        loop {
            #[cfg(test)]
            self.attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let keys = sorted(plan().map_err(Refused::Failed)?);
            if last.as_ref().is_some_and(|last| *last != keys) {
                // A plan that keeps changing is not admitted by waiting.
                if replanned {
                    return Err(Refused::Busy);
                }
                replanned = true;
            }
            let tree = tokio::time::timeout_at(deadline, Arc::clone(&self.tree).read_owned())
                .await
                .map_err(|_| Refused::Busy)?;
            // Closed, or fenced into a new generation, while this waited for
            // the tree: the work was admitted for a workspace that may be
            // gone, and neither a key nor the fence step is taken for it.
            // While the tree is held shared no root fence changes the life.
            if self.admitted(op) != Some(generation) {
                drop(tree);
                return Err(Refused::Busy);
            }
            let mut held = Vec::with_capacity(keys.len());
            for key in &keys {
                let guard = tokio::time::timeout_at(deadline, self.keys.lock(key))
                    .await
                    .map_err(|_| Refused::Busy)?;
                held.push(guard);
            }
            if !keys.iter().any(|key| self.fences.covers(key)) {
                if let Some(taken) = fence(&keys).map_err(Refused::Failed)? {
                    // Judged again with everything held, for a change of the
                    // life made without the tree.
                    if self.admitted(op) != Some(generation) {
                        drop(taken);
                        drop(held);
                        drop(tree);
                        return Err(Refused::Busy);
                    }
                    let lease = Lease(Arc::new(Holding {
                        _guards: held,
                        _tree: tree,
                        keys,
                        gate: Arc::clone(self),
                        #[cfg(test)]
                        op,
                        #[cfg(test)]
                        generation,
                        #[cfg(test)]
                        _held: detector::Held::acquire(depth, op),
                    }));
                    return Ok((lease, taken));
                }
            }
            drop(held);
            drop(tree);
            last = Some(keys);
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

    /// The gate's generation now.
    pub(crate) fn test_generation(&self) -> u64 {
        self.life().generation
    }

    /// Whether the gate admits ordinary work now.
    pub(crate) fn test_open(&self) -> bool {
        self.life().open
    }

    /// Begin a new generation as a root fence does, without its tree.
    pub(crate) fn test_advance_generation(&self) {
        self.life().generation += 1;
    }
}

/// What an admission holds: the tree lock shared and its keys, until its last
/// share drops ([`Lease::share`]). The keys go first, then the tree.
#[must_use]
pub(crate) struct Lease(Arc<Holding>);

/// The holdings of a lease, shared by its shares.
struct Holding {
    _guards: Vec<PathGuard>,
    _tree: OwnedRwLockReadGuard<()>,
    /// The paths of the keys held, sorted.
    keys: Vec<String>,
    gate: Arc<PathGate>,
    #[cfg(test)]
    op: Op,
    #[cfg(test)]
    generation: u64,
    #[cfg(test)]
    _held: detector::Held,
}

impl Lease {
    /// A share of this lease: what it holds is let go once every share has
    /// dropped. A task or a blocking job that owns part of the work a lease
    /// covers takes a share with it, so the work stays covered once its
    /// caller has dropped its own.
    pub(crate) fn share(&self) -> Lease {
        Lease(Arc::clone(&self.0))
    }

    /// A share of this lease for work on `path`, where it covers the path:
    /// it is `gate`'s, and it holds the path's key. A lease is verified this
    /// way and never admitted again, also for a read. Any other lease is
    /// [`Uncovered`].
    pub(crate) fn covering(&self, gate: &Arc<PathGate>, path: &str) -> Result<Lease, Uncovered> {
        if !Arc::ptr_eq(&self.0.gate, gate) || !self.holds(path) {
            return Err(Uncovered);
        }
        Ok(self.share())
    }

    /// Whether the lease holds `path`'s key.
    pub(crate) fn holds(&self, path: &str) -> bool {
        self.0
            .keys
            .binary_search_by(|key| key.as_str().cmp(path))
            .is_ok()
    }
}

#[cfg(test)]
impl Lease {
    /// What the lease was admitted for.
    pub(crate) fn op(&self) -> Op {
        self.0.op
    }

    /// The keys the lease holds, in the order it took them.
    pub(crate) fn keys(&self) -> Vec<&str> {
        self.0._guards.iter().map(PathGuard::path).collect()
    }

    /// The generation the lease was admitted in.
    pub(crate) fn generation(&self) -> u64 {
        self.0.generation
    }
}

/// A lock's guard held under a share of the lease that covers what the lock
/// guards: the share goes wherever the guard goes, into a task or a blocking
/// job that owns the guard, and the two drop together, the guard first. A
/// session's io lock is held so ([`Lease::covering`]).
pub(crate) struct Covered<G> {
    guard: G,
    cover: Lease,
}

impl<G> Covered<G> {
    /// `guard`, taken under `cover`, which covers what it guards.
    pub(crate) fn new(guard: G, cover: Lease) -> Self {
        Self { guard, cover }
    }

    /// The guard.
    pub(crate) fn guard(&self) -> &G {
        &self.guard
    }

    /// A share of the lease the guard is held under: what a holder takes the
    /// lock again under where a job it handed the guard to lost it.
    pub(crate) fn cover(&self) -> Lease {
        self.cover.share()
    }
}

/// The root fence ([`PathGate::fence`]): the tree held exclusive, with no
/// key, for as long as a reset or an import changes the gate's life around
/// its swap of the workspace. Held briefly: it waits for nothing.
#[must_use]
pub(crate) struct RootFence {
    _tree: OwnedRwLockWriteGuard<()>,
    gate: Arc<PathGate>,
    #[cfg(test)]
    _held: detector::Held,
}

impl RootFence {
    /// Close the gate to ordinary admissions and begin a new generation: no
    /// admission made in the old one holds anything now, and one that began
    /// in it is refused.
    pub(crate) fn close(&self) {
        let mut life = self.gate.life();
        life.open = false;
        life.generation += 1;
    }

    /// Open the gate to ordinary admissions, in the generation it is in.
    pub(crate) fn open(&self) {
        self.gate.life().open = true;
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

/// [`entry`], for a registry entry that runs to its end without an await:
/// the reaper's pass.
pub(crate) fn entry_now<T>(operation: impl FnOnce() -> T) -> T {
    #[cfg(test)]
    let operation = || detector::SCOPE.sync_scope(detector::entered(), operation);
    operation()
}

/// The tests' count of the leases an operation holds.
#[cfg(test)]
mod detector {
    use std::fmt::Debug;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// The root fence's admission, as the checks name it.
    #[derive(Debug)]
    pub(super) struct Root;

    tokio::task_local! {
        /// How many leases the operation this task runs for holds.
        pub(super) static SCOPE: Arc<AtomicUsize>;
    }

    pub(super) fn current() -> Option<Arc<AtomicUsize>> {
        SCOPE.try_with(Arc::clone).ok()
    }

    /// The operation's count, read before an admission takes anything: an
    /// admission with none to read is missing its instrumentation.
    pub(super) fn scoped(op: impl Debug) -> Arc<AtomicUsize> {
        let Some(depth) = current() else {
            panic!(
                "a {op:?} admission ran with no operation scope: its entry needs \
                 path_gate::top_level and its spawn path_gate::carry"
            );
        };
        depth
    }

    /// The operation's count, checked before an admission's first await: an
    /// admission that waits is made in an operation that holds no lease.
    pub(super) fn entering(op: impl Debug) -> Arc<AtomicUsize> {
        let depth = scoped(&op);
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
        pub(super) fn acquire(depth: Arc<AtomicUsize>, op: impl Debug) -> Self {
            let before = depth.fetch_add(1, Ordering::SeqCst);
            let held = Self(depth);
            assert_eq!(
                before, 0,
                "nested path gate admission: a {op:?} admission acquired while its operation \
                 took another lease"
            );
            held
        }

        /// A lease taken without waiting, counted in beside the operation's
        /// other leases: it waited for nothing, so it waited for none of
        /// them.
        pub(super) fn count_in(depth: Arc<AtomicUsize>) -> Self {
            depth.fetch_add(1, Ordering::SeqCst);
            Self(depth)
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
        assert!(top_level(async { gate.try_admit(Op::Reap, "a.md") })
            .await
            .is_none());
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
        assert!(top_level(async { gate.try_admit(Op::Reap, "a.md") })
            .await
            .is_some());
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

    /// An admission that never waits, outside any operation's scope, is
    /// missing its instrumentation as one that waits is.
    #[tokio::test]
    #[should_panic(expected = "admission ran with no operation scope")]
    async fn a_try_admission_with_no_operation_scope_fails() {
        let gate = PathGate::enabled();
        let _ = gate.try_admit(Op::Flush, "a.md");
    }

    /// A lease taken without waiting counts in its operation: an admission
    /// that waits, or a root fence, made while the operation holds one fails
    /// at its start as a nested admission does, and the same admission is
    /// admitted once the lease has dropped.
    #[tokio::test(start_paused = true)]
    async fn an_admission_that_waits_beside_its_operations_try_lease_fails() {
        let gate = PathGate::enabled();
        top_level(async {
            let tried = gate.try_admit(Op::Flush, "a.md").expect("a free path");
            let waits = || {
                let gate = Arc::clone(&gate);
                tokio::spawn(carry(async move {
                    gate.admit(Op::Write, keys(&["b.md"]), None).await.map(drop)
                }))
            };
            let failed = waits()
                .await
                .expect_err("an admission beside the try lease fails");
            assert!(
                panic_text(failed).contains("admission in an operation that holds a lease"),
                "fails at its start as a nested admission does"
            );
            let fencing = tokio::spawn(carry({
                let gate = Arc::clone(&gate);
                async move { gate.fence(None).await.map(drop) }
            }));
            let failed = fencing
                .await
                .expect_err("a root fence beside the try lease fails");
            assert!(
                panic_text(failed).contains("admission in an operation that holds a lease"),
                "the root fence fails at its start too"
            );
            drop(tried);
            assert_eq!(
                waits().await.unwrap(),
                Ok(()),
                "admitted once the try lease has dropped"
            );
        })
        .await;
    }

    /// A lease taken without waiting counts itself out when its last share
    /// drops, on a thread of its own too: its operation is then admitted
    /// again, and so is a task it carries.
    #[tokio::test(start_paused = true)]
    async fn a_try_lease_dropped_off_its_task_counts_out_of_its_operation() {
        let gate = PathGate::enabled();
        top_level(async {
            let tried = gate.try_admit(Op::Flush, "a.md").expect("a free path");
            let share = tried.share();
            drop(tried);
            std::thread::spawn(move || drop(share)).join().unwrap();
            let again = gate.admit(Op::Write, keys(&["a.md"]), None).await;
            assert!(
                again.is_ok(),
                "the operation holds no lease once its try lease drops"
            );
            drop(again);
            let owner = tokio::spawn(carry({
                let gate = Arc::clone(&gate);
                async move { gate.admit(Op::Read, keys(&["b.md"]), None).await.map(drop) }
            }));
            assert_eq!(owner.await.unwrap(), Ok(()));
        })
        .await;
    }

    /// A held lease covers work on a path only where it is the gate's own
    /// and holds the path's key: a lease of another gate, and one without
    /// the key, are refused. A share it answers holds the keys until the
    /// last share drops.
    #[tokio::test(start_paused = true)]
    async fn a_held_lease_covers_only_its_own_gates_keys() {
        let (gate, other) = (PathGate::enabled(), PathGate::enabled());
        let lease = top_level(gate.admit(Op::Delete, keys(&["a.md", "b.md"]), None))
            .await
            .expect("admitted");
        let theirs = top_level(other.admit(Op::Delete, keys(&["a.md"]), None))
            .await
            .expect("admitted");
        assert_eq!(
            theirs.covering(&gate, "a.md").err(),
            Some(Uncovered),
            "another gate's lease"
        );
        assert_eq!(
            lease.covering(&gate, "c.md").err(),
            Some(Uncovered),
            "a lease without the key"
        );
        let share = lease.covering(&gate, "b.md").expect("the gate's key");
        drop(lease);
        assert_eq!(gate.test_users("a.md"), 1, "the share holds the keys");
        drop(share);
        assert_eq!(gate.test_keys_in_use(), 0, "the last share lets them go");
        assert!(gate.test_tree_free());
    }

    /// The root fence takes the tree exclusive at once where it is free.
    /// Beside a shared lease it tries again on the retry cadence, a bounded
    /// number of times, and answers busy at its deadline, holding nothing,
    /// while a new shared admission is admitted at once all along: it never
    /// queues a writer.
    #[tokio::test(start_paused = true)]
    async fn the_root_fence_tries_on_the_pace_and_holds_back_no_shared_admission() {
        let gate = PathGate::enabled();
        let (start, before) = (Instant::now(), gate.test_attempts());
        let fence = top_level(gate.fence(None)).await.expect("a free tree");
        assert_eq!(start.elapsed(), Duration::ZERO, "at once");
        assert_eq!(gate.test_attempts() - before, 1, "in one attempt");
        assert!(!gate.test_tree_free(), "the fence holds the tree");
        drop(fence);

        let held = top_level(gate.admit(Op::Write, keys(&["a.md"]), None))
            .await
            .expect("admitted");
        let before = gate.test_attempts();
        let start = Instant::now();
        let fencing = tokio::spawn(top_level({
            let gate = Arc::clone(&gate);
            async move { gate.fence(None).await.map(drop) }
        }));
        // A shared admission made while the fence tries, a few of its ticks
        // in, is admitted at once.
        tokio::time::sleep(RETRY_PACE * 3 + RETRY_PACE / 2).await;
        let asked = Instant::now();
        let beside = top_level(gate.admit(Op::Read, keys(&["b.md"]), None))
            .await
            .expect("a shared admission beside a fence that tries");
        assert_eq!(asked.elapsed(), Duration::ZERO, "admitted at once");
        drop(beside);
        assert_eq!(fencing.await.unwrap(), Err(Busy));
        assert_eq!(start.elapsed(), ADMISSION_WAIT, "busy at its deadline");
        let made = gate.test_attempts() - before - 1;
        assert!((2..=101).contains(&made), "{made} attempts in a second");
        assert_eq!(gate.test_users("a.md"), 1, "the lease is as it was");

        drop(held);
        let start = Instant::now();
        assert!(top_level(gate.fence(None)).await.is_ok());
        assert_eq!(start.elapsed(), Duration::ZERO, "once the tree is free");
    }

    /// A root fence closes the gate to ordinary admissions and begins a new
    /// generation; lifecycle work is admitted meanwhile, in the new one. A
    /// second fence opens the gate, and ordinary work is admitted in the new
    /// generation.
    #[tokio::test(start_paused = true)]
    async fn a_root_fence_closes_the_gate_into_a_new_generation_and_opens_it() {
        let gate = PathGate::enabled();
        let fence = top_level(gate.fence(None)).await.expect("a free tree");
        fence.close();
        drop(fence);
        assert_eq!((gate.test_open(), gate.test_generation()), (false, 1));
        let start = Instant::now();
        let refused = top_level(gate.admit(Op::Write, keys(&["a.md"]), None)).await;
        assert!(matches!(refused, Err(Busy)), "ordinary work is refused");
        assert_eq!(start.elapsed(), Duration::ZERO, "at once");
        let closing = top_level(gate.admit(Op::Close, keys(&["a.md"]), None))
            .await
            .expect("lifecycle work is admitted");
        assert_eq!(closing.generation(), 1);
        drop(closing);

        let fence = top_level(gate.fence(None)).await.expect("a free tree");
        fence.open();
        drop(fence);
        let lease = top_level(gate.admit(Op::Write, keys(&["a.md"]), None))
            .await
            .expect("ordinary work is admitted again");
        assert_eq!(lease.generation(), 1, "in the new generation");
    }

    /// An admission records the generation it began in: one whose generation
    /// changed by the time it held everything is refused busy, holding
    /// nothing, and the next is admitted in the new generation.
    #[tokio::test(start_paused = true)]
    async fn an_admission_whose_generation_changed_before_it_held_everything_is_refused() {
        let gate = PathGate::enabled();
        let plan = || Ok::<_, Infallible>(keys(&["a.md"]));
        let fence = |_: &[String]| {
            gate.test_advance_generation();
            Ok(Some(()))
        };
        let answer = top_level(gate.admit_fenced(Op::Write, None, plan, fence)).await;
        assert!(matches!(answer, Err(Refused::Busy)), "a changed generation");
        assert_eq!(gate.test_keys_in_use(), 0);
        assert!(gate.test_tree_free());
        let lease = top_level(gate.admit(Op::Write, keys(&["a.md"]), None))
            .await
            .expect("admitted");
        assert_eq!(lease.generation(), 1);
    }

    /// An admission whose cutoff is not in the future answers busy before
    /// any attempt, though nothing contends: a cutoff at its start and one
    /// before it take neither the tree nor a key, and nothing is held.
    #[tokio::test(start_paused = true)]
    async fn an_admission_whose_cutoff_has_passed_answers_busy_before_any_attempt() {
        let gate = PathGate::enabled();
        let (start, before) = (Instant::now(), gate.test_attempts());
        let mut answers = Vec::new();
        for cutoff in [start, start - RETRY_PACE] {
            answers.push(
                top_level(gate.admit(Op::Write, keys(&["a.md"]), Some(cutoff)))
                    .await
                    .map(drop),
            );
        }
        assert_eq!(
            (
                answers,
                gate.test_attempts() - before,
                gate.test_keys_in_use(),
                gate.test_tree_free(),
                start.elapsed(),
            ),
            (vec![Err(Busy), Err(Busy)], 0, 0, true, Duration::ZERO),
            "(the answers, the attempts made, the keys in use, the tree free, the time taken)"
        );
        assert!(top_level(gate.admit(Op::Write, keys(&["a.md"]), None))
            .await
            .is_ok());
    }

    /// An admission judges its generation as soon as it holds the tree,
    /// before its keys and its fence step: one that waited for the tree while
    /// a root fence closed the gate into a new generation and opened it again
    /// is refused busy, its fence step never run, holding nothing.
    #[tokio::test(start_paused = true)]
    async fn an_admission_that_waited_for_the_tree_across_a_new_generation_runs_no_fence_step() {
        let gate = PathGate::enabled();
        let root = top_level(gate.fence(None)).await.expect("a free tree");
        let fenced = Arc::new(AtomicUsize::new(0));
        let before = gate.test_attempts();
        let admitting = tokio::spawn(top_level({
            let (gate, fenced) = (Arc::clone(&gate), Arc::clone(&fenced));
            async move {
                let plan = || Ok::<_, Infallible>(keys(&["a.md"]));
                let fence = |_: &[String]| {
                    fenced.fetch_add(1, Ordering::SeqCst);
                    Ok(Some(()))
                };
                gate.admit_fenced(Op::Write, None, plan, fence)
                    .await
                    .map(drop)
            }
        }));
        for _ in 0..10_000 {
            if gate.test_attempts() > before {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            gate.test_attempts() > before,
            "fixture: the admission waits for the tree"
        );
        root.close();
        root.open();
        drop(root);
        let answer = admitting.await.unwrap();
        assert_eq!(
            (
                matches!(answer, Err(Refused::Busy)),
                fenced.load(Ordering::SeqCst),
                gate.test_keys_in_use(),
                gate.test_tree_free(),
                gate.test_generation(),
            ),
            (true, 0, 0, true, 1),
            "(refused, fence steps run, keys in use, the tree free, the generation)"
        );
    }

    /// An admission's plan may change once between its attempts: one whose
    /// first attempt met contention and whose plan then changed is admitted
    /// on the changed keys.
    #[tokio::test(start_paused = true)]
    async fn a_plan_that_changes_once_is_admitted_on_the_changed_plan() {
        let gate = PathGate::enabled();
        let planned = AtomicUsize::new(0);
        let plan = || {
            let given: &[&str] = if planned.fetch_add(1, Ordering::SeqCst) == 0 {
                &["a.md"]
            } else {
                &["b.md", "a.md"]
            };
            Ok::<_, Infallible>(keys(given))
        };
        let fenced = AtomicUsize::new(0);
        let fence = |_: &[String]| {
            let contended = fenced.fetch_add(1, Ordering::SeqCst) == 0;
            Ok::<_, Infallible>((!contended).then_some(()))
        };
        let (lease, ()) = top_level(gate.admit_fenced(Op::Delete, None, plan, fence))
            .await
            .expect("the changed plan admits");
        assert_eq!(
            (lease.keys(), planned.load(Ordering::SeqCst)),
            (vec!["a.md", "b.md"], 2),
            "(the keys held, the plans made)"
        );
    }

    /// A plan that changes again after its one change answers busy at once,
    /// at its third attempt and long before the deadline: the third attempt
    /// takes neither the tree nor a key nor its fence step, and nothing is
    /// held after it.
    #[tokio::test(start_paused = true)]
    async fn a_plan_that_changes_twice_answers_busy_at_its_third_attempt() {
        let gate = PathGate::enabled();
        let planned = AtomicUsize::new(0);
        let plan = || {
            let attempt = planned.fetch_add(1, Ordering::SeqCst) + 1;
            Ok::<_, Infallible>(vec![format!("{attempt}.md")])
        };
        let fenced = AtomicUsize::new(0);
        let fence = |_: &[String]| {
            fenced.fetch_add(1, Ordering::SeqCst);
            Ok::<_, Infallible>(None::<()>)
        };
        let (start, before) = (Instant::now(), gate.test_attempts());
        let answer = top_level(gate.admit_fenced(Op::Delete, None, plan, fence)).await;
        assert!(
            matches!(answer, Err(Refused::Busy)),
            "a second change answers busy"
        );
        assert_eq!(
            (
                gate.test_attempts() - before,
                planned.load(Ordering::SeqCst),
                fenced.load(Ordering::SeqCst),
                start.elapsed(),
            ),
            (3, 3, 2, RETRY_PACE * 2),
            "(attempts, plans, fence steps, the time it took): busy at the third attempt's \
             tick"
        );
        assert_eq!(gate.test_keys_in_use(), 0);
        assert!(gate.test_tree_free());
    }

    /// A mutation's inventory before any change.
    const PLANNED: &[&str] = &["notes", "notes/a.md"];
    /// The inventory once a path was added under the prefix.
    const ADDED: &[&str] = &["notes", "notes/a.md", "notes/b.md"];
    /// The inventory once another changed.
    const CHANGED: &[&str] = &["notes", "notes/b.md"];

    /// A fake inventory step: its answers in turn, the last one again once
    /// they run out, counting its calls in `calls`.
    fn inventory<'a>(
        answers: &'a [Result<&'a [&'a str], &'static str>],
        calls: &'a AtomicUsize,
    ) -> impl Fn() -> Result<Vec<String>, &'static str> + 'a {
        move || {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            answers[call.min(answers.len() - 1)].map(keys)
        }
    }

    /// A fake claim: the fence at `notes`, lowered when it drops.
    struct Claimed(Arc<Fences>);

    impl Drop for Claimed {
        fn drop(&mut self) {
            self.0.lower(&keys(&["notes"]));
        }
    }

    /// A fake claim step: it raises the fence at `notes` in `gate`'s fences,
    /// counting its calls in `claims`.
    fn claim<'a>(
        gate: &'a PathGate,
        claims: &'a AtomicUsize,
    ) -> impl FnMut(&[String]) -> Result<Option<Claimed>, &'static str> + 'a {
        move |_| {
            claims.fetch_add(1, Ordering::SeqCst);
            Ok(gate
                .fences()
                .try_raise(&keys(&["notes"]))
                .then(|| Claimed(Arc::clone(gate.fences()))))
        }
    }

    /// Whether `gate` holds nothing: no key, no fence, not the tree.
    fn holds_nothing(gate: &PathGate) -> bool {
        gate.test_keys_in_use() == 0 && gate.fences().is_empty() && gate.test_tree_free()
    }

    /// A mutation whose inventory is the same under its keys and after its
    /// claim is admitted: it holds the inventory's keys and the claim's
    /// fence, having taken the inventory three times and claimed once, and
    /// lets both go when it drops.
    #[tokio::test(start_paused = true)]
    async fn a_mutation_whose_inventory_holds_still_is_admitted_with_its_claim() {
        let gate = PathGate::enabled();
        let (calls, claims) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let admitted = top_level(gate.admit_mutation(
            Op::Delete,
            None,
            inventory(&[Ok(ADDED)], &calls),
            claim(&gate, &claims),
        ))
        .await
        .expect("an inventory that holds still admits");
        assert_eq!(
            (
                admitted.keys.clone(),
                admitted.lease.keys(),
                calls.load(Ordering::SeqCst),
                claims.load(Ordering::SeqCst),
                gate.fences().covers("notes/c.md"),
            ),
            (keys(ADDED), ADDED.to_vec(), 3, 1, true),
            "(the keys, the lease's keys, inventories taken, claims, the prefix fenced)"
        );
        drop(admitted);
        assert!(holds_nothing(&gate), "the mutation lets everything go");
    }

    /// A mutation whose inventory differs under its keys claims nothing and
    /// plans again from what it found, its one replan; one that differs
    /// again answers busy at its third attempt, holding nothing.
    #[tokio::test(start_paused = true)]
    async fn a_mutation_whose_inventory_changes_under_its_keys_claims_nothing() {
        let gate = PathGate::enabled();
        let (calls, claims) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let before = gate.test_attempts();
        // Each attempt plans from one inventory and finds the next under its
        // keys.
        let script = [Ok(PLANNED), Ok(ADDED), Ok(ADDED), Ok(CHANGED), Ok(CHANGED)];
        let answer = top_level(gate.admit_mutation(
            Op::Delete,
            None,
            inventory(&script, &calls),
            claim(&gate, &claims),
        ))
        .await;
        assert!(matches!(answer, Err(Refused::Busy)), "a second change");
        assert_eq!(
            (
                claims.load(Ordering::SeqCst),
                calls.load(Ordering::SeqCst),
                gate.test_attempts() - before,
            ),
            (0, 5, 3),
            "(claims, inventories taken, attempts)"
        );
        assert!(holds_nothing(&gate));
    }

    /// A mutation whose inventory differs after its claim lets the claim go
    /// and plans again, its one replan; one that differs after its next
    /// claim too answers busy at its third attempt, and no fence is left.
    #[tokio::test(start_paused = true)]
    async fn a_mutation_whose_inventory_changes_after_its_claim_lets_the_claim_go() {
        let gate = PathGate::enabled();
        let (calls, claims) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let before = gate.test_attempts();
        // Each attempt finds its plan under its keys and the next inventory
        // after its claim.
        let script = [
            Ok(PLANNED),
            Ok(PLANNED),
            Ok(ADDED),
            Ok(ADDED),
            Ok(ADDED),
            Ok(CHANGED),
            Ok(CHANGED),
        ];
        let answer = top_level(gate.admit_mutation(
            Op::Delete,
            None,
            inventory(&script, &calls),
            claim(&gate, &claims),
        ))
        .await;
        assert!(matches!(answer, Err(Refused::Busy)), "a second change");
        assert_eq!(
            (
                claims.load(Ordering::SeqCst),
                calls.load(Ordering::SeqCst),
                gate.test_attempts() - before,
            ),
            (2, 7, 3),
            "(claims, inventories taken, attempts): each claim let go before the next"
        );
        assert!(holds_nothing(&gate));
    }

    /// An inventory or a claim that fails is the mutation's failure, at
    /// whichever step it fails, and nothing is held after it.
    #[tokio::test(start_paused = true)]
    async fn a_mutation_whose_inventory_or_claim_fails_is_refused_holding_nothing() {
        let gate = PathGate::enabled();
        let failed: Result<&[&str], &str> = Err("no inventory");
        for (step, script) in [
            ("its plan", vec![failed]),
            ("under its keys", vec![Ok(PLANNED), failed]),
            ("after its claim", vec![Ok(PLANNED), Ok(PLANNED), failed]),
        ] {
            let (calls, claims) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let answer = top_level(gate.admit_mutation(
                Op::Move,
                None,
                inventory(&script, &calls),
                claim(&gate, &claims),
            ))
            .await;
            assert!(
                matches!(answer, Err(Refused::Failed("no inventory"))),
                "an inventory that fails at {step}"
            );
            assert!(holds_nothing(&gate), "an inventory that fails at {step}");
        }
        let calls = AtomicUsize::new(0);
        let answer = top_level(gate.admit_mutation(
            Op::Move,
            None,
            inventory(&[Ok(PLANNED)], &calls),
            |_: &[String]| Err::<Option<Claimed>, _>("no claim"),
        ))
        .await;
        assert!(matches!(answer, Err(Refused::Failed("no claim"))));
        assert!(holds_nothing(&gate), "a claim that fails");
    }
}

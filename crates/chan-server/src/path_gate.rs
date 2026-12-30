//! The tenant's path gate: one per tenant, shared by the document and drawing
//! registries and the routes, so every registered path operation is admitted
//! in one order.
//!
//! A gate owns the tenant's tree lock, the exact per-path keys
//! ([`PathLocks`]), the fences ([`Fences`], component-prefix claims) and its
//! life. A caller names its operation ([`Op`]) and the gate, not the caller,
//! picks how it is admitted: every operation on paths is admitted shared at
//! its start. The gate has two exclusive admissions: the root fence
//! ([`PathGate::fence`]), which takes no key, and a fenced owner's exclusive
//! re-entry ([`Fenced::reenter_exclusive`]), which an operation makes only
//! after its shared admission turned into its fenced state, and which takes
//! the sealed keys. A shared admission takes, in this order, the tree lock,
//! a check of its life, each key in sorted unique order, a check that no
//! fence covers a key, the caller's own fence step (a history pin or a prefix
//! claim, taken without waiting) and a second check of its life. The whole
//! order of a path operation is then: a snapshot of the workspace cell, taken
//! without waiting and released; the tree; the sorted keys; fences and pins;
//! a session's `io_lock`; a document's record slot or a drawing's record
//! lock; lineage I/O; the registry map; the session state. An attached push
//! takes the slot and the state only, never the tree.
//!
//! An admission has one deadline: [`ADMISSION_WAIT`] from its start, or the
//! caller's earlier cutoff where a route owes its answer within a budget. The
//! waits for the tree and for the keys end at it, and a deadline not in the
//! future at the admission's start, a cutoff already passed, answers [`Busy`]
//! before any attempt. Contention at a fence or at the caller's fence step
//! lets go of everything held, the fence step's take, the keys, then the
//! tree, and tries again on a [`RETRY_PACE`] cadence of the monotonic clock,
//! never at or after the deadline. A tree or a key had only at or after the
//! deadline, however late its wait is polled, lets the keys and the tree go
//! and answers [`Busy`] with the fence step not run, and a fence step that
//! ends at or after it lets its take, the keys and the tree go and answers
//! [`Busy`]: no lease is granted at or after an admission's deadline. An
//! admission that reaches its deadline holds nothing and answers [`Busy`]:
//! HTTP 503 `path_busy` with `Retry-After: 1`, a socket's hello, a
//! `path-busy` error frame and a 1008 close, and a watcher reconcile keeps
//! its debt for its next event or tick. The flusher's tick tries each path
//! without waiting ([`PathGate::try_admit`]) and leaves a busy one, its debt
//! kept, to its next tick.
//!
//! An admission plans its keys at each attempt, and its plan may change once
//! between attempts: each attempt's sorted keys are compared with the
//! attempt's before, the first that differs is its one replan, and a second
//! that differs answers [`Busy`] at once, before it takes the tree. An
//! attempt whose plan is the one before's, met by contention at a key, a
//! fence or its fence step, tries again on the pace until the deadline.
//!
//! A mutation of a set of prefixes (a create, a delete, a move, a transfer) is
//! admitted in one order ([`PathGate::admit_mutation`]). It plans from its
//! inventory, the sorted paths it must hold: the prefixes, any paths it holds
//! by their exact keys alone beside them (a create's folders, a copy's
//! destination folder, the folders a move's destination lacks, the root's
//! key [`ROOT_KEY`] among them), and every indexed history and live document
//! and drawing at or under the prefixes. With
//! the tree and those keys held and no fence over them, it takes the inventory
//! again and requires it equal, claims the prefixes without waiting, which
//! raises their fences, takes the inventory a third time and requires it equal,
//! and checks its life. A difference or a refused claim lets go of everything,
//! the claim first, for the next attempt; an inventory or a claim that fails is
//! the admission's failure, with nothing held. The tenant composes the
//! inventory and the claim from its registries
//! ([`TenantWorkspace::admit_mutation`]); the gate knows neither.
//!
//! Each raise of fences mints an owner ([`FenceOwner`]), never given twice
//! in one gate's life, and the overlap rule gives each raised prefix one
//! owner. The gate reads a claim's owner ([`OwnedFences`]) and nothing else
//! of it. A mutation's admission turns into its fenced state
//! ([`Mutation::into_fenced`]): a [`Fenced`] value keeps the claim, the
//! sealed keys (the admission's sorted inventory), the generation it was
//! admitted in and its gate, and its share of the lease is let go. The
//! fences stay raised throughout, so a claim over a prefix leaves no moment
//! with neither a lease nor a fence, and the keys and the tree go once the
//! lease's last share drops. A fenced value holds no tree, no key and no
//! lease: its fences keep its claimed prefixes refused, and nothing else. A
//! sealed key no fence covers, a path held by its exact key alone, is held
//! by nobody meanwhile: any admission may take it and let it go, the shared
//! re-entry waits for it as any admission waits for a key and the exclusive
//! one tries it at each try and never waits for it, and what it guards is
//! to be looked at again under the re-entered lease. A claim over
//! no prefix raises no fence: its fenced value keeps nothing refused and
//! does not hold back the root fence, and once a root fence begins a new
//! generation beside it, its re-entry answers busy at once. Beside a raised
//! fence no root fence is had, so there the re-entry's look at its
//! generation is a guard. Dropping a fenced value drops the claim, which
//! lowers its fences on whatever thread drops it. Its owner re-enters shared
//! ([`Fenced::reenter`]) by one bounded admission at the value's own gate:
//! the tree shared, then the sealed keys in sorted order, planned from the
//! seal at every attempt and so never replanned, with no fence step, made
//! in the value's generation alone. The owner's own fences pass it, and
//! another owner's over a sealed key is contention, as any fence is to
//! every other admission. The lease a re-entry answers does not own the
//! claim: dropping it leaves the fences raised, the fenced state again.
//!
//! For a checked change of names the owner re-enters with the tree
//! exclusive instead ([`Fenced::reenter_exclusive`]), by one bounded
//! admission at the value's own gate. It judges its deadline, the gate's
//! life and its generation before it tries, then tries the tree on the root
//! fence's pace and never queues a writer. A try that has the tree looks at
//! the gate's life once, before it tries a key, and answers busy at once for
//! anything but the value's generation, a gate closed to the operation
//! included: one look is the whole judgment there, since no root fence
//! changes the life while the tree is held exclusive and the try has no
//! await. It then tries each sealed key in sorted order, never waiting for
//! one, and looks at the fences as the shared re-entry does; a key not had
//! or another owner's fence lets the keys and then the tree go for the next
//! try. While its lease ([`ExclusiveLease`]) lives no other lease of the
//! gate is had, and it covers no session or history work. It turns shared
//! in one step ([`ExclusiveLease::downgrade`]), every key kept and the tree
//! never free between, into a lease of the sealed keys; dropped without
//! that, it lets the keys and then the tree go and leaves the fences raised,
//! the fenced state again. Nothing turns a lease exclusive again: an
//! operation that wants the tree exclusive lets its lease go and re-enters.
//! Every other admission is refused by any fence over its keys, whoever
//! raised it, the holder of a fenced value's included.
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
//! carries a generation, and an admission is made in the one its caller
//! hands it (`expected`), never in the one the gate is in when it runs: it is
//! refused at its start, before any attempt, where the gate is not in that
//! generation, again where the generation changed by the time it holds the
//! tree, before it takes a key or runs its fence step, and is judged again
//! once it holds everything. A storage reset or a metadata import fences a
//! generation with two brief root fences: the first closes the gate and
//! begins a new generation, which its close answers, the second, once the
//! cell is filled again, opens it. A root fence asked for a generation the
//! gate has left is stale ([`FenceRefused::Stale`]) and is not had. A root
//! fence is not had beside a raised fence: with the tree exclusive no
//! admission is in its fence step, so a raised fence is work that holds its
//! fences alone, which a new generation begun under it would leave behind.
//! The root fence lets the tree go and tries again on its pace. A mutation,
//! whose claim raises the fences, is ordinary work and the gate admits it as
//! nothing else ([`PathGate::admit_mutation`]): asked for as lifecycle work
//! it is refused at once, and as ordinary work it is refused in a closed
//! gate at its start and again once it holds the tree, so no mutation
//! raises a fence in a closed gate.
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
//! it. A downgrade ([`ExclusiveLease::downgrade`]) moves the exclusive
//! lease's count into the shared lease it answers, counting nothing in or
//! out, so the operation holds one lease throughout.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chan_workspace::{Library, WatchHandle, Workspace};
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
use tokio::time::{Instant, MissedTickBehavior};

use crate::path_locks::{PathGuard, PathLocks};
use crate::state::StateAccessError;

// The modules the gate mounts (`collab_sessions`, `doc_sessions`,
// `hosted_text`, `indexer`, `scene_sessions`) and its adapters (`control`,
// `lifecycle`, `session`) are private to it, so code outside names only what
// the re-exports below carry of them. A test build declares each
// crate-visible under the same path, so tests outside keep their paths.
#[cfg(not(test))]
#[path = "collab_sessions/mod.rs"]
mod collab_sessions;
#[cfg(test)]
#[path = "collab_sessions/mod.rs"]
pub(crate) mod collab_sessions;
#[cfg(not(test))]
mod control;
#[cfg(test)]
pub(crate) mod control;
#[cfg(not(test))]
#[path = "doc_sessions/mod.rs"]
mod doc_sessions;
#[cfg(test)]
#[path = "doc_sessions/mod.rs"]
pub(crate) mod doc_sessions;
pub(crate) mod host;
#[cfg(not(test))]
#[path = "hosted_text.rs"]
mod hosted_text;
#[cfg(test)]
#[path = "hosted_text.rs"]
pub(crate) mod hosted_text;
mod http;
#[cfg(not(test))]
#[path = "indexer.rs"]
mod indexer;
#[cfg(test)]
#[path = "indexer.rs"]
pub(crate) mod indexer;
#[cfg(not(test))]
mod lifecycle;
#[cfg(test)]
pub(crate) mod lifecycle;
pub(crate) mod moves;
pub(crate) mod op;
pub(crate) mod read;
#[cfg(not(test))]
#[path = "scene_sessions/mod.rs"]
mod scene_sessions;
#[cfg(test)]
#[path = "scene_sessions/mod.rs"]
pub(crate) mod scene_sessions;
#[cfg(not(test))]
mod session;
#[cfg(test)]
pub(crate) mod session;
#[cfg(test)]
pub(crate) mod witness;

pub(crate) use control::{
    cell_refusal, dispatch_workspace, ControlAdapter, OpenRoutingError, WindowHost,
    WorkspaceCommand, WorkspaceRelError,
};
pub(crate) use doc_sessions::recovery::{held_paths, Unsettled};
pub(crate) use http::attachments::PostAttachmentsArms;
pub(crate) use http::files::{
    ConflictResolutionBody, DeleteFileQuery, FilesystemUpload, GetFsPathArms, GetFsPathInput,
    PostFsUploadArms, PostFsUploadInput, PutFsPathArms, PutFsPathInput, ReadFileQuery,
    UploadRootQuery, WriteFileQuery,
};
pub(crate) use http::open::OpenArms;
pub(crate) use http::sessions::{ByTenant, SessionEnd};
pub(crate) use http::terminal_files::{
    TerminalFsRead, TerminalFsUpload, TerminalReadArms, TerminalUploadArms,
};
pub(crate) use http::{endpoint, GateTicket, Row};
pub(crate) use indexer::spine::{parent_dir, IndexingDirectoryState, IndexingStateNode};
pub(crate) use indexer::{IndexStatus, IndexerHealth};
pub(crate) use lifecycle::metadata::ImportArchive;
pub(crate) use lifecycle::storage::ResetBody;
pub(crate) use session::doc::{DocQuery, SyncBody};
pub(crate) use session::scene::SceneQuery;
// Tests outside this module tree name fixtures of two of the thin handlers'
// modules by the modules' paths: a creation's plan hold, by the open route's
// tests, and the team write's, by the control socket's tests, which run on
// unix only.
#[cfg(test)]
pub(crate) use http::files;
#[cfg(all(test, unix))]
pub(crate) use http::team_config;

/// How long one admission may wait, its contention retries included.
pub(in crate::path_gate) const ADMISSION_WAIT: Duration = Duration::from_secs(1);

/// How often a contended admission tries again.
const RETRY_PACE: Duration = Duration::from_millis(10);

/// What an admission is for. The gate admits each one shared, or with the
/// tree exclusive where a fenced owner re-enters so
/// ([`Fenced::reenter_exclusive`]); the root fence ([`PathGate::fence`]) is
/// an admission of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::path_gate) enum Op {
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
pub(in crate::path_gate) struct Uncovered;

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
    /// A durable move decision holds this path until recovery releases it.
    Held(String),
    /// The plan or the fence step failed; nothing is held.
    Failed(E),
}

/// Why a root fence ([`PathGate::fence`]) was not had. It holds nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::path_gate) enum FenceRefused {
    /// [`Busy`]: the tree was not had, with no fence raised, by the deadline.
    Busy,
    /// The gate has left the generation the fence was asked for: a swap that
    /// waited behind another one's would take that one's replacement.
    Stale,
}

impl From<Busy> for FenceRefused {
    fn from(_: Busy) -> Self {
        Self::Busy
    }
}

/// What a mutation's admission hands back ([`PathGate::admit_mutation`]): its
/// claim, the inventory whose keys it holds, and its lease. The claim goes
/// first when it drops, then the keys and the tree; or it turns into its
/// fenced state ([`Self::into_fenced`]).
#[must_use]
pub(in crate::path_gate) struct Mutation<C> {
    pub(in crate::path_gate) claim: C,
    /// The inventory, sorted: the keys the lease holds.
    pub(in crate::path_gate) keys: Vec<String>,
    pub(in crate::path_gate) lease: Lease,
}

impl<C: OwnedFences> Mutation<C> {
    /// The admission turned into its fenced state: the claim and the sealed
    /// keys kept, with the generation and the gate the lease was admitted
    /// at, and this share of the lease let go. The fences stay raised
    /// throughout. The keys and the tree go when the lease's last share
    /// drops ([`Lease::share`]), so the turn is whole only then: a caller
    /// turns once every job it gave a share to has returned, and hands the
    /// fenced value on only after the turn. From then on only the claimed
    /// prefixes are refused: a sealed key no fence covers is free to any
    /// admission until a re-entry takes it again ([`Fenced`]).
    pub(in crate::path_gate) fn into_fenced(self) -> Fenced<C> {
        let Self { claim, keys, lease } = self;
        let fenced = Fenced {
            claim,
            keys,
            generation: lease.0.generation,
            gate: Arc::clone(&lease.0.gate),
        };
        drop(lease);
        fenced
    }
}

mod subset;
use subset::ParentGrant;

/// A mutation's admission in its fenced state ([`Mutation::into_fenced`]):
/// its claim, its sealed keys, the generation it was admitted in and the
/// gate it was admitted at. It holds no tree, no key and no lease: its
/// claim's fences alone keep every other admission from the claimed
/// prefixes and every path under them, and keep the root fence from being
/// had, and its owner, the claim's ([`OwnedFences`]), re-enters, with the
/// tree shared ([`Self::reenter`]) or exclusive ([`Self::reenter_exclusive`]).
///
/// A workspace copy, a move, a folder's delete and the delete of a file on
/// another device are the mutations that turn: a copy re-enters shared to
/// publish; a move and a folder's delete on the trash's device re-enter with
/// the tree exclusive for their renames; and a staged delete, a folder's or
/// a file's on another device, re-enters to publish its staged copy and to
/// settle, a folder's with the tree exclusive, turned shared once it has
/// published, and a file's shared, then shared for each batch of its
/// removal and for its release. A sealed key no fence covers, a path held by
/// its exact key alone (a copy's destination folder, the root's key for a
/// copy into the root), is held by nobody in the fenced state: any admission
/// may take it and let it go, a shared re-entry waits for it as any admission
/// waits for a key and an exclusive one tries it at each try and never waits
/// for it, and what it guards is to be looked at again under the re-entered
/// lease. A claim over
/// no prefix raises no fence: its fenced value keeps nothing refused and does
/// not hold back the root fence, and once a root fence begins a new
/// generation beside it, its re-entry answers busy at once.
///
/// Dropping it drops the claim, which releases its index rows and lowers
/// the fences on whatever thread drops it, with no I/O. One
/// that is never dropped keeps its claimed prefixes refused and, where it
/// raised a fence, the root fence busy, so whatever owns one must be a value
/// whose drop is certain.
#[must_use]
pub(in crate::path_gate) struct Fenced<C> {
    claim: C,
    /// The admission's inventory, sorted: the keys a re-entry takes.
    keys: Vec<String>,
    generation: u64,
    gate: Arc<PathGate>,
}

impl<C: OwnedFences> Fenced<C> {
    /// Re-enter `op` as the fences' owner: one admission at the value's own
    /// gate, bounded as every admission is, in `enter`'s loop, made in the
    /// value's generation with its owner's fences passing. It takes the tree
    /// shared, then each sealed key in sorted order, then looks at the
    /// fences: one of another owner over a sealed key lets the keys and then
    /// the tree go and tries again on the pace, and the owner's own pass. No
    /// inventory is taken and no fence step runs. Anything but the value's
    /// generation, a gate closed to `op` included, answers [`Busy`] at once.
    ///
    /// The lease does not own the claim: dropping it lets the keys and then
    /// the tree go and leaves the fences raised, the fenced state again.
    /// [`Busy`] holds nothing and leaves the value as it was; each call is a
    /// fresh admission with a deadline of its own.
    pub(in crate::path_gate) async fn reenter(
        &self,
        op: Op,
        cutoff: Option<Instant>,
    ) -> Result<Lease, Busy> {
        let owner = Admission::Owner(self.claim.owner());
        let plan = || Ok::<_, Infallible>(self.keys.clone());
        match self
            .gate
            .enter(op, self.generation, cutoff, owner, plan, |_| Ok(Some(())))
            .await
        {
            Ok((lease, ())) => Ok(lease),
            Err(Refused::Busy | Refused::Held(_)) => Err(Busy),
            Err(Refused::Failed(never)) => match never {},
        }
    }

    /// Re-enter `op` as the fences' owner with the tree exclusive, for a
    /// checked change of names ([`ExclusiveLease`]): one admission at the
    /// value's own gate, bounded as every admission is. Before it tries, a
    /// deadline not in the future, a gate closed to `op` and a generation
    /// but the value's each answer [`Busy`] with nothing tried. Then it tries
    /// on the root fence's pace ([`PathGate::fence`]), never queueing a
    /// writer, and a try that has the tree goes on with no await: anything
    /// but the value's generation, a gate closed to `op` included, lets the
    /// tree go and answers [`Busy`] at once; each sealed key in sorted order
    /// is tried and never waited for, and one not had lets the keys taken
    /// and then the tree go for the next try; a fence of another owner over
    /// a sealed key does the same, and the owner's own pass. No inventory is
    /// taken and no fence step runs.
    ///
    /// It is admitted only while no lease of the gate lives, the caller's own
    /// among them: a share of the lease the caller turned, one a job took or
    /// one that covers an io guard ([`Covered`]), keeps the tree shared, and
    /// the re-entry then tries against it until its deadline and answers
    /// [`Busy`]; in tests an operation that still holds a share fails at
    /// once, as a nested admission. So a caller lets every share go before
    /// it re-enters.
    ///
    /// The lease does not own the claim: dropping it lets the keys and then
    /// the tree go and leaves the fences raised, the fenced state again.
    /// [`Busy`] holds nothing and leaves the value as it was; each call is a
    /// fresh admission with a deadline of its own, and a future dropped
    /// while it waits for its next try holds nothing.
    pub(in crate::path_gate) async fn reenter_exclusive(
        &self,
        op: Op,
        cutoff: Option<Instant>,
    ) -> Result<ExclusiveLease, Busy> {
        self.exclusive_keys(op, &self.keys, None, cutoff).await
    }

    async fn exclusive_keys(
        &self,
        op: Op,
        keys: &[String],
        grant: Option<&ParentGrant>,
        cutoff: Option<Instant>,
    ) -> Result<ExclusiveLease, Busy> {
        #[cfg(test)]
        let depth = detector::entering(op);
        let gate = &self.gate;
        let start = Instant::now();
        let deadline = PathGate::deadline(start, cutoff);
        if deadline <= start {
            return Err(Busy);
        }
        let Some(current) = gate.admitted(op) else {
            return Err(Busy);
        };
        if current != self.generation {
            return Err(Busy);
        }
        let owner = self.claim.owner();
        let (tree, guards) = gate
            .exclusive(start, deadline, |tree| {
                // No root fence changes the life while the tree is held
                // exclusive, and the try has no await from here to its
                // answer, so this one look is the whole judgment.
                if gate.admitted(op) != Some(self.generation) {
                    drop(tree);
                    return Err(Busy);
                }
                // A key is held or waited for only under the tree shared, so
                // with it exclusive every key is free but one a test holds;
                // a wait here would hold back every admission of the gate.
                let mut guards = Vec::with_capacity(keys.len());
                for key in keys {
                    let Some(guard) = gate.keys.try_lock(key) else {
                        drop(guards);
                        drop(tree);
                        return Ok(None);
                    };
                    guards.push(guard);
                }
                // With the tree exclusive no admission is in its fence step,
                // so this look at the fences is exact.
                let (version, entries) = gate.filter.snapshot();
                if let Some(grant) = grant {
                    grant.validate(self, keys, true)?;
                }
                if keys.iter().any(|key| entries.get(key, false).is_some()) {
                    return Err(Busy);
                }
                if keys
                    .iter()
                    .any(|key| gate.fences.covered_by_another(key, owner))
                    || gate.filter.version() != version
                {
                    drop(guards);
                    drop(tree);
                    return Ok(None);
                }
                Ok(Some((tree, guards)))
            })
            .await?;
        #[cfg(test)]
        if !gate.witness.admission(op, keys, self.generation) {
            drop(guards);
            drop(tree);
            return Err(Busy);
        }
        Ok(ExclusiveLease {
            _guards: guards,
            _tree: tree,
            keys: keys.to_vec(),
            gate: Arc::clone(gate),
            generation: self.generation,
            #[cfg(test)]
            op,
            #[cfg(test)]
            _held: detector::Held::acquire(depth, op),
        })
    }

    /// The sealed keys, sorted: the keys a re-entry takes, shared
    /// ([`Self::reenter`]) or exclusive ([`Self::reenter_exclusive`]).
    pub(in crate::path_gate) fn sealed_keys(&self) -> &[String] {
        &self.keys
    }
}

/// `keys` in sorted unique order, the order an admission takes them in.
fn sorted(mut keys: Vec<String>) -> Vec<String> {
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Whether `path` is `prefix` or lies under it at a component boundary. The
/// empty prefix covers every path.
pub(in crate::path_gate) fn under(path: &str, prefix: &str) -> bool {
    prefix.is_empty()
        || path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The key of the workspace root, the empty path: the key a create holds for
/// the root where it creates there, and a copy where it copies there. An exact
/// key only, never a claim prefix and never a prefix a session registry is
/// asked about: [`under`] puts every path under the empty prefix, so a claim at
/// it would fence the whole tree and an inventory at it would name every
/// history, while the registries' lookups at or under a path put no path under
/// it.
pub(crate) const ROOT_KEY: &str = "";

/// The owner of the fences one raise raised: minted by [`Fences`] at each
/// raise that succeeds, and never given twice in one gate's life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::path_gate) struct FenceOwner(u64);

/// A claim whose fences the gate is given, as the gate sees it: the owner
/// of those fences, and nothing else.
pub(in crate::path_gate) trait OwnedFences {
    /// The owner of the claim's fences.
    fn owner(&self) -> FenceOwner;
}

/// The tenant's raised fences: component-prefix claims, each covering its
/// prefix and every path under it, present or absent, and each raised by
/// one owner. No admission enters a covered path but its owner's re-entry,
/// shared ([`Fenced::reenter`]) or exclusive ([`Fenced::reenter_exclusive`]).
/// A leaf lock, never held across an await; where the history index's state
/// lock is held too, that one is taken first.
#[derive(Debug, Default)]
pub(crate) struct Fences {
    raised: Mutex<Raised>,
    filter: Arc<moves::filter::MoveFilter>,
    moves: Arc<moves::MoveTable>,
}

/// The raised fences, and how many owners were minted.
#[derive(Debug, Default)]
struct Raised {
    /// Each raised prefix and its owner.
    prefixes: BTreeMap<String, FenceOwner>,
    /// The owners minted so far: the next one's id.
    minted: u64,
    version: u64,
    #[cfg(test)]
    probes: std::cell::Cell<usize>,
}

impl Raised {
    // Overlapping prefixes can only belong to one owner. A successful
    // ancestor lookup therefore answers both coverage and ownership.
    fn owner(&self, path: &str) -> Option<FenceOwner> {
        moves::filter::ancestors(path).find_map(|p| {
            #[cfg(test)]
            self.probes.set(self.probes.get() + 1);
            self.prefixes.get(p).copied()
        })
    }

    fn overlaps(&self, prefix: &str) -> bool {
        prefix.is_empty()
            || self.owner(prefix).is_some()
            || moves::filter::descendant(&self.prefixes, prefix).is_some()
    }

    fn mint(&mut self) -> FenceOwner {
        let owner = FenceOwner(self.minted);
        self.minted += 1;
        owner
    }

    fn install(&mut self, prefixes: &[String], owner: FenceOwner) {
        self.version += 1;
        self.prefixes
            .extend(prefixes.iter().map(|p| (p.clone(), owner)));
    }
}

impl Fences {
    pub(in crate::path_gate) fn version(&self) -> u64 {
        self.raised().version
    }

    fn raised(&self) -> MutexGuard<'_, Raised> {
        self.raised.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a raised fence covers `path`, whoever raised it.
    pub(crate) fn covers(&self, path: &str) -> bool {
        self.raised().owner(path).is_some()
    }

    /// Whether a raised fence of any owner but `owner` covers `path`.
    pub(in crate::path_gate) fn covered_by_another(&self, path: &str, owner: FenceOwner) -> bool {
        self.raised()
            .owner(path)
            .is_some_and(|raised| raised != owner)
    }

    /// Whether no fence is raised.
    pub(crate) fn is_empty(&self) -> bool {
        self.raised().prefixes.is_empty()
    }

    /// Raise a fence at each of `prefixes` under one new owner, unless a
    /// raised fence covers one of them or lies under one: then raise none
    /// and answer None. An empty `prefixes` raises nothing and answers an
    /// owner.
    pub(in crate::path_gate) fn try_raise(&self, prefixes: &[String]) -> Option<FenceOwner> {
        let version = self.filter.check_prefixes(prefixes).ok()?;
        let owner = self.raise(prefixes)?;
        if self.filter.version() != version {
            self.lower(prefixes);
            return None;
        }
        Some(owner)
    }

    fn raise(&self, prefixes: &[String]) -> Option<FenceOwner> {
        let mut raised = self.raised();
        if prefixes.iter().any(|prefix| raised.overlaps(prefix)) {
            return None;
        }
        let owner = raised.mint();
        raised.install(prefixes, owner);
        Some(owner)
    }

    fn extend(&self, owner: FenceOwner, prefixes: &[String]) -> Result<(), Busy> {
        let version = self.filter.check_prefixes(prefixes).map_err(|_| Busy)?;
        {
            let mut raised = self.raised();
            if prefixes.iter().any(|p| raised.overlaps(p)) {
                return Err(Busy);
            }
            raised.install(prefixes, owner);
        }
        if self.filter.version() != version {
            self.lower(prefixes);
            return Err(Busy);
        }
        Ok(())
    }

    fn reown(&self, owner: FenceOwner, prefixes: &[String]) -> Result<FenceOwner, Busy> {
        let mut raised = self.raised();
        if prefixes
            .iter()
            .any(|p| raised.prefixes.get(p) != Some(&owner))
        {
            return Err(Busy);
        }
        let next = raised.mint();
        raised.install(prefixes, next);
        Ok(next)
    }

    /// A surviving member can need a narrower prefix than the one
    /// released. The change of coverage is one step in the fence map.
    fn retain(&self, owner: FenceOwner, old: &[String], keep: &[String]) {
        let mut raised = self.raised();
        for prefix in old {
            raised.prefixes.remove(prefix);
        }
        raised.install(keep, owner);
    }

    /// Lower the fences at `prefixes`: the overlap rule gives each raised
    /// prefix one owner, so this lowers that owner's fence.
    pub(in crate::path_gate) fn lower(&self, prefixes: &[String]) {
        let mut raised = self.raised();
        raised.version += 1;
        for prefix in prefixes {
            raised.prefixes.remove(prefix);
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

#[derive(Clone, Copy)]
enum Admission<'a> {
    Ordinary,
    Owner(FenceOwner),
    Repair(&'a moves::filter::RepairPass),
}

/// One tenant's gate. See the module doc.
pub(crate) struct PathGate {
    tree: Arc<RwLock<()>>,
    keys: Arc<PathLocks>,
    fences: Arc<Fences>,
    pub(in crate::path_gate) moves: Arc<moves::MoveTable>,
    pub(in crate::path_gate) filter: Arc<moves::filter::MoveFilter>,
    life: Mutex<Life>,
    /// How many attempts the gate's admissions have made.
    #[cfg(test)]
    attempts: std::sync::atomic::AtomicUsize,
    /// What tests read of the gate's admissions and of the effects applied
    /// without one.
    #[cfg(test)]
    witness: witness::Log,
}

impl PathGate {
    /// A closed gate: ordinary admissions answer busy until [`Self::enable`].
    pub(in crate::path_gate) fn new() -> Arc<Self> {
        let fences = Arc::new(Fences::default());
        Arc::new(Self {
            tree: Arc::default(),
            keys: Arc::default(),
            moves: Arc::clone(&fences.moves),
            filter: Arc::clone(&fences.filter),
            fences,
            life: Mutex::default(),
            #[cfg(test)]
            attempts: Default::default(),
            #[cfg(test)]
            witness: Default::default(),
        })
    }

    /// Open the gate to ordinary admissions.
    pub(in crate::path_gate) fn enable(&self) {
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

    /// The gate's life as it is now: its generation, and whether it is open
    /// to ordinary admissions. It takes the life's own lock, briefly, and
    /// neither the workspace cell nor the tree: what a ticket is minted in,
    /// and what an operation that admits no path checks before its effect.
    fn sampled(&self) -> (u64, bool) {
        let life = self.life();
        (life.generation, life.open)
    }

    /// The generation the gate is in now. A hosted call reads it with its
    /// snapshot of the workspace cell ([`TenantWorkspace::snapshot_at`]) and
    /// carries it to each admission it makes, which the gate refuses once
    /// it has left that generation.
    pub(in crate::path_gate) fn generation(&self) -> u64 {
        self.life().generation
    }

    /// Whether the gate is open to ordinary admissions in the generation
    /// `expected`: one take of the life's own lock, so the two are judged in
    /// one look.
    fn open_in(&self, expected: u64) -> bool {
        let life = self.life();
        life.open && life.generation == expected
    }

    /// The deadline of an admission that starts at `start`.
    fn deadline(start: Instant, cutoff: Option<Instant>) -> Instant {
        cutoff.map_or(start + ADMISSION_WAIT, |cutoff| {
            cutoff.min(start + ADMISSION_WAIT)
        })
    }

    /// Whether `deadline` has come: the clock is at it or past it.
    fn reached(deadline: Instant) -> bool {
        Instant::now() >= deadline
    }

    /// Admit `op` to `keys` in the generation `expected` ([`Self::enter`]).
    pub(in crate::path_gate) async fn admit(
        self: &Arc<Self>,
        op: Op,
        expected: u64,
        keys: Vec<String>,
        cutoff: Option<Instant>,
    ) -> Result<Lease, Busy> {
        self.admit_checked(op, expected, keys, cutoff)
            .await
            .map_err(|_| Busy)
    }

    /// A foreground path operation distinguishes a held move from
    /// contention so the caller knows when a retry cannot help.
    pub(in crate::path_gate) async fn admit_checked(
        self: &Arc<Self>,
        op: Op,
        expected: u64,
        keys: Vec<String>,
        cutoff: Option<Instant>,
    ) -> Result<Lease, Refused<Infallible>> {
        let plan = || Ok::<_, Infallible>(keys.clone());
        self.enter(op, expected, cutoff, Admission::Ordinary, plan, |_| {
            Ok(Some(()))
        })
        .await
        .map(|(lease, ())| lease)
    }

    /// Admit `op` in the generation `expected` to the keys `plan` names, and
    /// with them held take what `fence` takes: a history pin or a prefix
    /// claim, never waiting. `fence` is given the sorted keys and answers
    /// None on contention, or where what it finds under them differs from
    /// the plan; the next attempt runs `plan` again.
    pub(in crate::path_gate) async fn admit_fenced<T, E>(
        self: &Arc<Self>,
        op: Op,
        expected: u64,
        cutoff: Option<Instant>,
        plan: impl FnMut() -> Result<Vec<String>, E>,
        fence: impl FnMut(&[String]) -> Result<Option<T>, E>,
    ) -> Result<(Lease, T), Refused<E>> {
        self.enter(op, expected, cutoff, Admission::Ordinary, plan, fence)
            .await
    }

    /// Admit `op` in the generation `expected` to a mutation of a set of
    /// prefixes, in the order the module doc gives: `inventory` names the
    /// paths the mutation must hold, and `claim`, given them sorted, claims
    /// the prefixes over exactly those paths without waiting, answering None
    /// where a claim stands in its way. The admission plans from the
    /// inventory; with the tree and its keys held and no fence over them it
    /// takes the inventory again, claims, and takes the inventory a third
    /// time, and holds only where both equal its plan. Otherwise it lets the
    /// claim go, then the keys and the tree, and the next attempt plans again
    /// ([`Self::enter`]). An inventory or a claim that fails is
    /// [`Refused::Failed`], with nothing held.
    ///
    /// A mutation is ordinary work. Asked for as lifecycle work
    /// ([`Op::lifecycle`]) it is [`Refused::Busy`] at once, open gate or
    /// closed, before any attempt and with neither the inventory nor the
    /// claim asked: a fence raised in a closed gate would keep the root
    /// fence that opens it from ever being had.
    pub(in crate::path_gate) async fn admit_mutation<C, E>(
        self: &Arc<Self>,
        op: Op,
        expected: u64,
        cutoff: Option<Instant>,
        inventory: impl Fn() -> Result<Vec<String>, E>,
        mut claim: impl FnMut(&[String]) -> Result<Option<C>, E>,
    ) -> Result<Mutation<C>, Refused<E>> {
        if op.lifecycle() {
            return Err(Refused::Busy);
        }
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
        let (lease, (claim, keys)) = self
            .enter(op, expected, cutoff, Admission::Ordinary, &inventory, fence)
            .await?;
        Ok(Mutation { claim, keys, lease })
    }

    /// Admit `op` to `path` in the generation `expected` now, or not at all:
    /// the reaper's probe and the flusher's tick. The tree is taken before
    /// the gate's life is judged: while it is held shared no root fence
    /// changes the life, so the lease holds in the generation it was judged
    /// in. A gate closed to `op`, or in another generation, answers None
    /// with the tree let go and no key taken. Its lease counts in its
    /// operation as any lease does, beside the operation's other leases,
    /// since an admission that never waits cannot wait for its own operation.
    pub(in crate::path_gate) fn try_admit(
        self: &Arc<Self>,
        op: Op,
        expected: u64,
        path: &str,
    ) -> Option<Lease> {
        #[cfg(test)]
        let depth = detector::scoped(op);
        let tree = Arc::clone(&self.tree).try_read_owned().ok()?;
        if self.admitted(op) != Some(expected) {
            return None;
        }
        let key = self.keys.try_lock(path)?;
        let version = self.filter.version();
        if self.filter.coverage(path).is_some() || self.fences.covers(path) {
            return None;
        }
        let key = self.filter.confirm(version, key).ok()?;
        #[cfg(test)]
        if !self.witness.admission(op, &[path.to_owned()], expected) {
            drop(key);
            drop(tree);
            return None;
        }
        Some(Lease(Arc::new(Holding {
            _guards: vec![key],
            _tree: tree,
            keys: vec![path.to_owned()],
            gate: Arc::clone(self),
            generation: expected,
            #[cfg(test)]
            op,
            #[cfg(test)]
            _held: detector::Held::count_in(depth),
        })))
    }

    /// The root fence, for a reset's or an import's swap of the workspace:
    /// the tree exclusive, with no key and no fence raised. It never queues a
    /// writer, which would hold back every shared admission behind it: it
    /// tries at once, then again on the [`RETRY_PACE`] cadence of the
    /// monotonic clock, ticks it missed skipped, strictly before its deadline
    /// ([`ADMISSION_WAIT`], or the caller's earlier `cutoff`), and answers
    /// [`FenceRefused::Busy`] at it. A try that has the tree while a fence
    /// is raised lets it go: a raised fence is work that holds its fences
    /// alone ([`Fenced`]), which a new generation begun under it would leave
    /// behind. Meanwhile shared admissions come and go. It admits whether the
    /// gate is open or closed.
    ///
    /// Asked for a generation (`expected`), each try that has the tree first
    /// compares it with the gate's: a gate that has left it lets the tree go
    /// and answers [`FenceRefused::Stale`] at once, with no further try and
    /// before any look at the fences, so a swap that waited behind another
    /// one's never takes that one's replacement. Asked for none, it is never
    /// stale.
    pub(in crate::path_gate) async fn fence(
        self: &Arc<Self>,
        expected: Option<u64>,
        cutoff: Option<Instant>,
    ) -> Result<RootFence, FenceRefused> {
        #[cfg(test)]
        let depth = detector::entering(detector::Root);
        let start = Instant::now();
        let deadline = Self::deadline(start, cutoff);
        let tree = self
            .exclusive(start, deadline, |tree| {
                // No root fence changes the life while the tree is held
                // exclusive, so this one look holds until the tree goes.
                if expected.is_some_and(|expected| expected != self.life().generation) {
                    drop(tree);
                    return Err(FenceRefused::Stale);
                }
                // With the tree exclusive no admission is in its fence step,
                // so this look at the fences is exact, and a fence lowered
                // meanwhile lets a later try have the tree.
                if self.fences.is_empty() {
                    return Ok(Some(tree));
                }
                drop(tree);
                Ok(None)
            })
            .await?;
        Ok(RootFence {
            _tree: tree,
            gate: Arc::clone(self),
            #[cfg(test)]
            expected,
            #[cfg(test)]
            _held: detector::Held::acquire(depth, detector::Root),
        })
    }

    /// The paced tries of the gate's two exclusive admissions, the root
    /// fence ([`Self::fence`]) and a fenced owner's exclusive re-entry
    /// ([`Fenced::reenter_exclusive`]). It never queues a writer, which would
    /// hold back every shared admission that comes after it: each try takes
    /// the tree by `try_write_owned` alone. The first is made at once,
    /// whatever `deadline` is: a caller that answers busy for a deadline not
    /// in the future looks before it calls, as the exclusive re-entry does,
    /// and the root fence makes no such look and tries once. Each later try
    /// is made on the [`RETRY_PACE`] cadence of the monotonic clock from
    /// `start`, ticks it missed skipped, strictly before `deadline`, where it
    /// answers [`Busy`], turned into the caller's error. A try that has the
    /// tree hands it to `tried`, which answers what admits, None once it has
    /// let the tree go for the next try, or an error once it has let it go
    /// for an answer now. Between two tries nothing is held, and the wait for
    /// the next one is the only await.
    async fn exclusive<T, E: From<Busy>>(
        &self,
        start: Instant,
        deadline: Instant,
        mut tried: impl FnMut(OwnedRwLockWriteGuard<()>) -> Result<Option<T>, E>,
    ) -> Result<T, E> {
        let mut pace = tokio::time::interval_at(start + RETRY_PACE, RETRY_PACE);
        pace.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            #[cfg(test)]
            self.attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Ok(tree) = Arc::clone(&self.tree).try_write_owned() {
                if let Some(admitted) = tried(tree)? {
                    return Ok(admitted);
                }
            }
            let next = tokio::select! {
                biased;
                () = tokio::time::sleep_until(deadline) => None,
                at = pace.tick() => Some(at),
            };
            if next.is_none() || Instant::now() >= deadline {
                return Err(Busy.into());
            }
        }
    }

    /// The one loop of every shared admission, made in the generation
    /// `expected` its caller hands it or not at all: a gate closed to `op`
    /// or in another generation refuses it at its start, before any attempt,
    /// and it is judged again once it holds the tree and once it holds
    /// everything. A fenced owner passes its own fences. Recovery can
    /// substitute its staged coverage while the store remains blocked.
    ///
    /// A tree or a key had only at or after the deadline, however late its
    /// wait is polled, lets the keys and the tree go and answers
    /// [`Refused::Busy`] with the fence step not run, and a fence step that
    /// ends at or after it lets its take, the keys and the tree go and
    /// answers [`Refused::Busy`]: no lease is granted at or after the
    /// admission's deadline.
    async fn enter<T, E>(
        self: &Arc<Self>,
        op: Op,
        expected: u64,
        cutoff: Option<Instant>,
        admission: Admission<'_>,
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
        // The generation is the caller's, never the one the gate is in when
        // this runs: a gate that left it, or is closed to `op`, refuses here,
        // before any attempt is counted.
        if self.admitted(op) != Some(expected) {
            return Err(Refused::Busy);
        }
        let mut pace = tokio::time::interval_at(start + RETRY_PACE, RETRY_PACE);
        pace.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // The keys the attempt before planned, and whether the plan changed
        // once already.
        let mut last: Option<Vec<String>> = None;
        let mut replanned = false;
        let mut filter_changes = 0;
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
            if self.admitted(op) != Some(expected) {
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
            // A timeout polls its wait before its delay, so a wait polled
            // only at or after the deadline takes a lock let go meanwhile:
            // the keys and then the tree are let go, and the fence step is
            // not run.
            if Self::reached(deadline) {
                drop(held);
                drop(tree);
                return Err(Refused::Busy);
            }
            let (version, entries) = match admission {
                Admission::Repair(pass) if self.open_in(expected) => {
                    pass.snapshot(&self.filter).map_err(|_| Refused::Busy)?
                }
                Admission::Repair(_) => return Err(Refused::Busy),
                _ => self.filter.snapshot(),
            };
            if let Some(coverage) = keys.iter().find_map(|key| entries.get(key, false)) {
                return Err(coverage.refused());
            }
            // A fence over a key is contention, any owner's for an ordinary
            // admission and another owner's for a re-entry.
            let fenced = match admission {
                Admission::Ordinary | Admission::Repair(_) => {
                    keys.iter().any(|key| self.fences.covers(key))
                }
                Admission::Owner(owner) => keys
                    .iter()
                    .any(|key| self.fences.covered_by_another(key, owner)),
            };
            let tentative = if fenced { Ok(None) } else { fence(&keys) };
            match self.filter.confirm(version, tentative) {
                Err(Busy) => {
                    filter_changes += 1;
                    if filter_changes == 3 {
                        return Err(Refused::Busy);
                    }
                }
                Ok(Err(error)) => return Err(Refused::Failed(error)),
                Ok(Ok(None)) => {}
                Ok(Ok(Some(taken))) => {
                    // Judged again with everything held: the life, for a
                    // change made without the tree, and the deadline, for a
                    // fence step that ended at or after it.
                    if self.admitted(op) != Some(expected) || Self::reached(deadline) {
                        drop(taken);
                        drop(held);
                        drop(tree);
                        return Err(Refused::Busy);
                    }
                    #[cfg(test)]
                    if !self.witness.admission(op, &keys, expected) {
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
                        generation: expected,
                        #[cfg(test)]
                        op,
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

    /// The tree lock, taken as a writer that queues, as no operation of this
    /// gate takes it: the root fence and an exclusive re-entry hold it
    /// exclusive too, but only by tries that never queue.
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

    /// Whether a read of `path` is admitted now without waiting, in the
    /// generation the gate is in ([`Self::try_admit`]): a test outside this
    /// module tree sees a tenant's gate open through it. The lease is let go
    /// before it answers.
    pub(crate) fn test_admits_read(self: &Arc<Self>, path: &str) -> bool {
        self.try_admit(Op::Read, self.test_generation(), path)
            .is_some()
    }

    /// The gate's records of its admissions and of the effects applied
    /// without one.
    pub(crate) fn test_witness(&self) -> &witness::Log {
        &self.witness
    }

    /// Begin a new generation as a root fence does, without its tree.
    pub(crate) fn test_advance_generation(&self) {
        self.life().generation += 1;
    }

    /// Close the gate to ordinary admissions as a root fence does, without
    /// its tree and in the generation it is in.
    pub(crate) fn test_close(&self) {
        self.life().open = false;
    }
}

/// What an admission holds, or an exclusive lease turned shared
/// ([`ExclusiveLease::downgrade`]): the tree lock shared and its keys, until
/// its last share drops ([`Lease::share`]). The keys go first, then the tree.
#[must_use]
pub(in crate::path_gate) struct Lease(Arc<Holding>);

/// The holdings of a lease, shared by its shares.
struct Holding {
    _guards: Vec<PathGuard>,
    _tree: OwnedRwLockReadGuard<()>,
    /// The paths of the keys held, sorted.
    keys: Vec<String>,
    gate: Arc<PathGate>,
    /// The generation the lease was admitted in.
    generation: u64,
    #[cfg(test)]
    op: Op,
    #[cfg(test)]
    _held: detector::Held,
}

impl Lease {
    /// A share of this lease: what it holds is let go once every share has
    /// dropped. A task or a blocking job that owns part of the work a lease
    /// covers takes a share with it, so the work stays covered once its
    /// caller has dropped its own.
    pub(in crate::path_gate) fn share(&self) -> Lease {
        Lease(Arc::clone(&self.0))
    }

    /// A share of this lease for work on `path`, where it covers the path:
    /// it is `gate`'s, and it holds the path's key. A lease is verified this
    /// way and never admitted again, also for a read. Any other lease is
    /// [`Uncovered`].
    pub(in crate::path_gate) fn covering(
        &self,
        gate: &Arc<PathGate>,
        path: &str,
    ) -> Result<Lease, Uncovered> {
        if !Arc::ptr_eq(&self.0.gate, gate) || !self.holds(path) {
            return Err(Uncovered);
        }
        Ok(self.share())
    }

    /// Whether the lease holds `path`'s key.
    pub(in crate::path_gate) fn holds(&self, path: &str) -> bool {
        self.0
            .keys
            .binary_search_by(|key| key.as_str().cmp(path))
            .is_ok()
    }

    /// The generation the lease was admitted in.
    pub(in crate::path_gate) fn generation(&self) -> u64 {
        self.0.generation
    }
}

#[cfg(test)]
impl Lease {
    /// What the lease was admitted for.
    pub(in crate::path_gate) fn op(&self) -> Op {
        self.0.op
    }

    /// The keys the lease holds, in the order it took them.
    pub(in crate::path_gate) fn keys(&self) -> Vec<&str> {
        self.0._guards.iter().map(PathGuard::path).collect()
    }
}

/// What a fenced owner's exclusive re-entry holds
/// ([`Fenced::reenter_exclusive`]): the tree lock exclusive and the sealed
/// keys, until it drops or turns shared ([`Self::downgrade`]). The keys go
/// first, then the tree. It is one value, with no share, and it does not own
/// the claim: dropped on whatever thread, it leaves the fences raised, the
/// fenced state again.
///
/// It covers no work on a session's path: that work asks for a [`Lease`]
/// that covers the path ([`Lease::covering`]), so no io lock, record slot,
/// flush, record step or retirement is taken under it. While it lives no
/// other lease of its gate is had: an admission that waits does so for the
/// tree, with no key taken, until its deadline; a try answers none; and the
/// root fence and every other exclusive re-entry try on their pace. Of the
/// work the gate admits, only a push of an attached page, which takes no
/// lease, goes on. So its holder holds it for a checked change of names and
/// nothing else, and waits for nothing while it does (no session lock, no
/// workspace cell, no transfer lane, no client): every other operation on
/// the tenant's paths waits for it.
#[must_use]
pub(in crate::path_gate) struct ExclusiveLease {
    _guards: Vec<PathGuard>,
    _tree: OwnedRwLockWriteGuard<()>,
    /// The paths of the keys held, sorted.
    keys: Vec<String>,
    gate: Arc<PathGate>,
    /// The generation the lease was admitted in.
    generation: u64,
    #[cfg(test)]
    op: Op,
    #[cfg(test)]
    _held: detector::Held,
}

impl ExclusiveLease {
    /// The lease turned shared, on whatever thread: the tree guard downgraded
    /// in one step (`OwnedRwLockWriteGuard::downgrade`), which keeps one hold
    /// of the lock and opens the rest to shared admissions, so the tree is
    /// never free and no writer takes it between; and every key moved into
    /// the lease as it is, none let go and none taken. An admission that
    /// waited for the tree has it from here, since no operation queues a
    /// writer ahead of it, and one that wants a sealed key waits for it as
    /// for any held key. The answer is an ordinary lease of
    /// the sealed keys, which does not own the claim. Nothing turns a lease
    /// exclusive again: an operation that wants the tree exclusive lets its
    /// lease go and re-enters.
    pub(in crate::path_gate) fn downgrade(self) -> Lease {
        Lease(Arc::new(Holding {
            _guards: self._guards,
            _tree: self._tree.downgrade(),
            keys: self.keys,
            gate: self.gate,
            generation: self.generation,
            #[cfg(test)]
            op: self.op,
            #[cfg(test)]
            _held: self._held,
        }))
    }

    /// Whether the lease holds `path`'s key.
    #[cfg(test)]
    pub(in crate::path_gate) fn holds(&self, path: &str) -> bool {
        self.keys
            .binary_search_by(|key| key.as_str().cmp(path))
            .is_ok()
    }
}

#[cfg(test)]
impl ExclusiveLease {
    /// What the lease was admitted for.
    pub(in crate::path_gate) fn op(&self) -> Op {
        self.op
    }

    /// The keys the lease holds, in the order it took them.
    pub(in crate::path_gate) fn keys(&self) -> Vec<&str> {
        self._guards.iter().map(PathGuard::path).collect()
    }

    /// The generation the lease was admitted in.
    pub(in crate::path_gate) fn generation(&self) -> u64 {
        self.generation
    }
}

/// A lock's guard held under a share of the lease that covers what the lock
/// guards: the share goes wherever the guard goes, into a task or a blocking
/// job that owns the guard, and the two drop together, the guard first. A
/// session's io lock is held so ([`Lease::covering`]).
pub(in crate::path_gate) struct Covered<G> {
    guard: G,
    cover: Lease,
}

impl<G> Covered<G> {
    /// `guard`, taken under `cover`, which covers what it guards.
    pub(in crate::path_gate) fn new(guard: G, cover: Lease) -> Self {
        Self { guard, cover }
    }

    /// The guard.
    pub(in crate::path_gate) fn guard(&self) -> &G {
        &self.guard
    }

    /// A share of the lease the guard is held under: what a holder takes the
    /// lock again under where a job it handed the guard to lost it.
    pub(in crate::path_gate) fn cover(&self) -> Lease {
        self.cover.share()
    }
}

/// The root fence ([`PathGate::fence`]): the tree held exclusive, with no
/// key, for as long as a reset or an import changes the gate's life around
/// its swap of the workspace. Held briefly: it waits for nothing.
#[must_use]
pub(in crate::path_gate) struct RootFence {
    #[cfg(test)]
    expected: Option<u64>,
    _tree: OwnedRwLockWriteGuard<()>,
    gate: Arc<PathGate>,
    #[cfg(test)]
    _held: detector::Held,
}

impl RootFence {
    /// Close the gate to ordinary admissions and begin a new generation, and
    /// answer it: the generation the fence's owner hands its own work. No
    /// admission made in the old one holds anything now, and one made for it
    /// is refused.
    pub(in crate::path_gate) fn close(&self) -> u64 {
        let mut life = self.gate.life();
        life.open = false;
        life.generation += 1;
        #[cfg(test)]
        self.gate.witness.record(witness::Entry::Fence {
            origin: witness::origin(),
            expected: self.expected,
            began: life.generation,
        });
        life.generation
    }

    /// Open the gate to ordinary admissions, in the generation it is in.
    pub(in crate::path_gate) fn open(&self) {
        self.gate.life().open = true;
    }
}

/// Workspace + its notify watcher. Replaced wholesale by /api/storage/
/// reset: drop the cell, run chan-workspace's reset_workspace, reopen, store
/// a fresh cell. The watch_handle is `Option` only because reset
/// must take it out before dropping the inner Workspace (the watcher
/// holds a callback that references the same broadcast channel; we
/// keep it tidy by dropping the handle first).
pub(in crate::path_gate) struct WorkspaceCell {
    workspace: Arc<Workspace>,
    watch_handle: Option<WatchHandle>,
    /// Background indexer for the live workspace. Replaced wholesale
    /// on /api/storage/reset (the new workspace needs a fresh indexer
    /// pinned to its `Arc<Workspace>`). Drop = abort = workers stop.
    indexer: Arc<indexer::Indexer>,
}

/// The lock over a tenant's [`WorkspaceCell`]. Handlers, sockets and the
/// session tasks look into it without waiting (`try_read`): a held cell
/// answers busy. A storage reset, a metadata import and a hold on the
/// editors take its write guard for their whole span and await their work
/// with it held, and whatever waits for it waits in async code: no thread of
/// the blocking pool waits for the cell, so a holder whose work needs that
/// pool always finds a thread.
pub(in crate::path_gate) type WorkspaceCellLock = tokio::sync::RwLock<Option<WorkspaceCell>>;

/// What a mutation of a set of prefixes holds from its admission
/// ([`TenantWorkspace::admit_mutation`]): the keys of every path it may
/// touch, the claim whose fences keep a new admission from adding a path
/// under the prefixes, and the lease it hands to the session and history work
/// it does on those paths. It holds them to its end, or until it turns into its
/// fenced state ([`Self::into_fenced`]), which lets the keys and the lease
/// go and keeps the claim. The claim goes first when it drops, then the
/// keys and the tree.
pub(in crate::path_gate) struct MutationPaths {
    /// The paths whose keys the lease holds, sorted: the prefixes, the paths
    /// held by their exact keys beside them, and every indexed history and
    /// live document and drawing at or under the prefixes.
    pub(in crate::path_gate) keys: Vec<String>,
    _claim: doc_sessions::Claim,
    pub(in crate::path_gate) lease: Lease,
}

/// A mutation's paths in their fenced state ([`MutationPaths::into_fenced`]):
/// the claim and the sealed keys, with no lease.
pub(in crate::path_gate) type FencedPaths = Fenced<doc_sessions::Claim>;

/// The folders a streamed disk-path write must make, registered as
/// provisional from before its stage job starts until the write has ended,
/// its take-back of them included, and every folder a move's destination
/// lacked, registered from before its seal's job is spawned until the move
/// has ended (`http::files::seal_move`): for each folder, how many live
/// holds ([`ProvisionalHold`]) name it, and a count of the holds of a folder
/// or more that were let go. While a hold names a folder, the write or the
/// move that holds it may still remove that folder, if the write ends with
/// its file not holding its body or the move renames nothing.
///
/// A caller that must not build on such a folder takes a mark
/// ([`Self::mark`]) before its look at its folders, under its lease, and asks
/// [`Self::settled_since`] after it, with the folders it found: true means no
/// hold names any of them and none was let go between the two, so none of
/// them was provisional at any time in between.
///
/// An entry is a folder's workspace-relative path exactly as
/// [`chan_workspace::MissingFolders::missing`] holds it, which is the
/// spelling the gate's keys and `session_path` use
/// (`chan_workspace::fs_ops::rel_path_text`): `/` between components, no
/// leading or trailing slash, no empty or `.` component. The root is never an
/// entry. A caller of [`Self::settled_since`] spells its folders so.
///
/// The lock is a `std` one, held across no await and no file operation; a
/// poisoned one is recovered, as the sessions' state locks are.
#[derive(Default)]
pub(in crate::path_gate) struct ProvisionalFolders(Mutex<(HashMap<String, usize>, u64)>);

impl ProvisionalFolders {
    fn lock(&self) -> std::sync::MutexGuard<'_, (HashMap<String, usize>, u64)> {
        // A poisoned lock is recovered: nothing done under the guard panics,
        // so no change of the counts is left half made.
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Register `folders` as provisional until the returned hold drops: each
    /// is counted up once. A hold of no folder registers nothing, and its
    /// drop counts no release.
    pub(in crate::path_gate) fn hold(self: &Arc<Self>, folders: &[String]) -> ProvisionalHold {
        if !folders.is_empty() {
            let mut held = self.lock();
            for folder in folders {
                *held.0.entry(folder.clone()).or_default() += 1;
            }
        }
        ProvisionalHold {
            registry: Arc::clone(self),
            folders: folders.to_vec(),
        }
    }

    /// How many holds of a folder or more were let go so far: the mark a
    /// caller takes before its look, for [`Self::settled_since`].
    pub(in crate::path_gate) fn mark(&self) -> u64 {
        self.lock().1
    }

    /// Whether no hold was let go since `mark` and none names any of
    /// `folders`, spelled as entries are. An empty list answers by the mark
    /// alone: true while no hold was let go since it.
    pub(in crate::path_gate) fn settled_since(&self, mark: u64, folders: &[String]) -> bool {
        let held = self.lock();
        held.1 == mark && folders.iter().all(|folder| !held.0.contains_key(folder))
    }
}

/// A streamed write's registration of the folders it makes, or a move's of
/// the folders its destination lacked, as provisional
/// ([`ProvisionalFolders::hold`]): its drop counts each folder down, removes
/// an entry that reaches zero, and counts one release.
pub(in crate::path_gate) struct ProvisionalHold {
    registry: Arc<ProvisionalFolders>,
    folders: Vec<String>,
}

impl Drop for ProvisionalHold {
    fn drop(&mut self) {
        if self.folders.is_empty() {
            return;
        }
        let mut held = self.registry.lock();
        for folder in &self.folders {
            if let Some(count) = held.0.get_mut(folder) {
                *count -= 1;
                if *count == 0 {
                    held.0.remove(folder);
                }
            }
        }
        held.1 += 1;
    }
}

impl MutationPaths {
    /// The mutation turned into its fenced state
    /// ([`Mutation::into_fenced`]):
    /// the claim's fences stay raised and the sealed keys are kept, and the
    /// keys and the tree go once the lease's last share drops, so a caller
    /// turns once every job it gave a share to has returned. Its owner
    /// re-enters, with the tree shared
    /// ([`Fenced::reenter`]) or, for a
    /// checked change of names, exclusive
    /// ([`Fenced::reenter_exclusive`]).
    /// A workspace copy, a move, a folder's delete and the delete of a file
    /// on another device are the mutations that turn; a move and a folder's
    /// delete re-enter exclusive for their renames, and every other re-entry
    /// is shared. Meanwhile only the claimed
    /// prefixes are refused: an exact key beside them (a copy's
    /// destination folder, the root's key for a copy into the root) is free to
    /// any admission, so what it guards is looked at again under the
    /// re-entered lease, and a mutation of no prefix keeps nothing refused.
    pub(in crate::path_gate) fn into_fenced(self) -> FencedPaths {
        Mutation {
            claim: self._claim,
            keys: self.keys,
            lease: self.lease,
        }
        .into_fenced()
    }
}

/// One tenant's workspace as the path gate's own code holds it: the cell
/// that carries the live workspace and its indexer, the tenant's gate, both
/// editor registries, the registry of provisional folders and the flag an
/// owed reopen raises, and beside them the tenant's root, the library's
/// registry handle and the tenant's scope. Clones share every part. The
/// fields are private to this module tree, so code outside it reaches the
/// workspace, and the host behind the scope, only through what this type
/// offers.
#[derive(Clone)]
pub(crate) struct TenantWorkspace {
    recovery: Arc<moves::recovery::Owner>,
    cell: Arc<WorkspaceCellLock>,
    /// The root the tenant was built over, resolved at boot. It is the
    /// tenant's for life, a reset or an import reopening against it, so the
    /// library's reads of the tenant's own row name it
    /// ([`Self::export_metadata`]) whatever the cell holds.
    root: PathBuf,
    /// The registry the tenant's workspace is a row of. A read projects what
    /// it needs of a row ([`Self::workspace_entry`]); the handle and its rows
    /// stay in this module tree.
    library: Library,
    gate: Arc<PathGate>,
    docs: Arc<doc_sessions::DocRegistry>,
    scenes: Arc<scene_sessions::SceneRegistry>,
    /// The folders the tenant's streamed writes and moves must make, each
    /// held as provisional while the write or the move that holds it may
    /// still remove it ([`ProvisionalFolders`]).
    provisional: Arc<ProvisionalFolders>,
    /// Set while the tenant owes its cell a workspace, which tells an empty
    /// cell that is being filled again from one that is missing.
    reopen_owed: Arc<AtomicBool>,
    /// What serves the tenant: the host that mounted it, a standalone
    /// serve whose one workspace it is, or neither. A caller outside this
    /// module tree is given one answer of the host's at a time
    /// ([`Self::managed_window_membership`]), never the scope or the host.
    scope: chan_library::UnserveScope,
}

/// A tenant's host could not say whether a window is one of its own
/// ([`TenantWorkspace::managed_window_membership`]): there is no host to
/// ask, or its answer failed. The question can be asked again.
#[derive(Debug)]
pub(crate) struct MembershipUnavailable;

/// The parts a tenant's workspace is assembled from
/// ([`TenantWorkspace::assemble`]).
pub(in crate::path_gate) struct TenantParts {
    /// The cell that carries the live workspace and its indexer.
    pub(in crate::path_gate) cell: Arc<WorkspaceCellLock>,
    /// The root the state serves.
    pub(in crate::path_gate) root: PathBuf,
    /// The registry handle the tenant's workspace is a row of.
    pub(in crate::path_gate) library: Library,
    /// The tenant's gate.
    pub(in crate::path_gate) gate: Arc<PathGate>,
    /// The document registry built over `gate`.
    pub(in crate::path_gate) docs: Arc<doc_sessions::DocRegistry>,
    /// The drawing registry built over `gate`.
    pub(in crate::path_gate) scenes: Arc<scene_sessions::SceneRegistry>,
    /// The registry of provisional folders the state's routes hold and mark.
    pub(in crate::path_gate) provisional: Arc<ProvisionalFolders>,
    /// The flag the tenant's reopen asks set and clear.
    pub(in crate::path_gate) reopen_owed: Arc<AtomicBool>,
    /// The scope the tenant is served in.
    pub(in crate::path_gate) scope: chan_library::UnserveScope,
}

impl TenantWorkspace {
    /// The tenant's workspace over its parts ([`TenantParts`]).
    pub(in crate::path_gate) fn assemble(parts: TenantParts) -> Self {
        let TenantParts {
            cell,
            root,
            library,
            gate,
            docs,
            scenes,
            provisional,
            reopen_owed,
            scope,
        } = parts;
        Self {
            recovery: Arc::default(),
            cell,
            root,
            library,
            gate,
            docs,
            scenes,
            provisional,
            reopen_owed,
            scope,
        }
    }

    /// Snapshot the cell's workspace and indexer together without waiting
    /// for a reset or an import that holds it: one `try_read`, a clone of
    /// each, and the guard let go, so the two are of one cell state and a
    /// caller holds no lock through its work. A held cell is
    /// [`StateAccessError::Busy`].
    pub(in crate::path_gate) fn snapshot(
        &self,
    ) -> Result<(Arc<Workspace>, Arc<indexer::Indexer>), StateAccessError> {
        let cell = self.cell.try_read().map_err(|_| StateAccessError::Busy)?;
        let Some(cell) = cell.as_ref() else {
            return Err(self.empty_cell());
        };
        Ok((cell.workspace.clone(), cell.indexer.clone()))
    }

    /// Snapshot the cell's workspace and the gate's generation together,
    /// under one read guard of the cell, without waiting for a reset or an
    /// import that holds it: a held cell is [`StateAccessError::Busy`] at
    /// once. A reset or an import holds the cell's writer while it closes
    /// the gate into a new generation, so the two are of one workspace. The
    /// workspace comes back weak, never as the strong clone
    /// [`Self::snapshot`] answers: a hosted call that holds it while it
    /// waits keeps no reset's or import's drain from completing, and each
    /// admission it makes carries the generation, which the gate refuses
    /// once a reset or an import began another, so none reaches a workspace
    /// swapped in after the snapshot.
    pub(in crate::path_gate) fn snapshot_at(
        &self,
    ) -> Result<(std::sync::Weak<Workspace>, u64), StateAccessError> {
        let cell = self.cell.try_read().map_err(|_| StateAccessError::Busy)?;
        let Some(cell) = cell.as_ref() else {
            return Err(self.empty_cell());
        };
        Ok((Arc::downgrade(&cell.workspace), self.gate.generation()))
    }

    /// What an empty cell is: a workspace being reopened while the tenant
    /// owes it one, else missing.
    fn empty_cell(&self) -> StateAccessError {
        if self.reopen_owed.load(Ordering::SeqCst) {
            StateAccessError::Reopening
        } else {
            StateAccessError::Missing
        }
    }

    /// Whether `state` is this tenant's own: whether the tenant it holds is
    /// this one, told by the gate, which the tenant's builder makes one of
    /// and every clone of the tenant shares. An operation that takes a
    /// state runs its effects through it as well as through the tenant it
    /// is called on, so it asks this first
    /// ([`Admit::verify_on`](op::Admit::verify_on)); an open, which takes
    /// the state only for a create, asks it there.
    fn owns_state(&self, state: &crate::state::AppState) -> bool {
        Arc::ptr_eq(&self.gate, &state.workspace.gate)
    }

    /// The sorted unique paths a mutation of `prefixes` must hold: the
    /// prefixes themselves, the paths `exact` names beside them, and every
    /// indexed history at or under the prefixes, as the document index names
    /// them
    /// ([`DocRegistry::indexed_paths`](crate::path_gate::doc_sessions::DocRegistry::indexed_paths)),
    /// and every live document and drawing at or under them. An index whose
    /// inventory is incomplete is the error.
    fn mutation_inventory(
        &self,
        prefixes: &[String],
        exact: &[String],
    ) -> Result<Vec<String>, chan_workspace::ChanError> {
        let mut paths = self.docs.indexed_paths(prefixes)?;
        for prefix in prefixes {
            paths.extend(self.docs.paths_at_or_under(prefix));
            paths.extend(self.scenes.paths_at_or_under(prefix));
        }
        paths.extend_from_slice(exact);
        paths.sort_unstable();
        paths.dedup();
        Ok(paths)
    }

    /// Whether every path of the tenant's inventory at or under `prefixes`
    /// now ([`Self::mutation_inventory`], with no exact path) is one of
    /// `sealed`, sorted: a subset, never an equality. A move sweeps its
    /// destinations once it is admitted, retiring histories and evicting
    /// sessions, so its inventory may have lost paths since its seal; what
    /// this refuses is a path that came. It takes the history index's lock
    /// and each registry's map lock, each a `std` lock held across no await
    /// and no file operation, and its work grows with the index's rows
    /// times the prefixes. An inventory that fails is the error.
    pub(in crate::path_gate) fn inventory_stands(
        &self,
        prefixes: &[String],
        sealed: &[String],
    ) -> Result<bool, chan_workspace::ChanError> {
        let inventory = self.mutation_inventory(prefixes, &[])?;
        Ok(inventory
            .iter()
            .all(|path| sealed.binary_search(path).is_ok()))
    }

    /// Admit `op` to a mutation of `prefixes` in the generation `expected`,
    /// the one entry of every route that creates, deletes, moves or
    /// transfers paths: the gate's mutation admission
    /// ([`PathGate::admit_mutation`])
    /// over this tenant's inventory ([`Self::mutation_inventory`]), the
    /// prefixes claimed in the document index over the histories it names. A
    /// standing claim lets go of everything and the gate tries again until
    /// the admission's deadline, where it answers busy. An inventory that
    /// changed under the keys is planned again once, and a second change
    /// answers busy at once. An inventory that fails is the admission's
    /// failure.
    ///
    /// `exact` names paths held by their exact keys alone beside the
    /// prefixes, a create's folders, a copy's destination folder and the
    /// folders a move's destination lacks: they join the inventory, so the
    /// lease holds them in the gate's one order and each look again at the
    /// inventory takes them, and they are neither claimed nor looked under,
    /// so a create never fences the folder it creates in, a copy never fences
    /// the folder it copies into, and the root's key
    /// ([`ROOT_KEY`]) never covers the tree.
    /// `cutoff` ends the admission earlier than its own deadline, as the
    /// gate's cutoff does.
    pub(in crate::path_gate) async fn admit_mutation(
        &self,
        workspace: &Arc<Workspace>,
        op: Op,
        expected: u64,
        prefixes: &[String],
        exact: &[String],
        cutoff: Option<Instant>,
    ) -> Result<MutationPaths, Refused<chan_workspace::ChanError>> {
        if self.gate.admitted(op) != Some(expected) {
            return Err(Refused::Busy);
        }
        let filter = &self.gate.filter;
        filter
            .check_prefixes(prefixes)
            .map_err(moves::filter::Coverage::refused)?;
        let docs = &self.docs;
        docs.ensure_inventory(workspace).await;
        let inventory = || self.mutation_inventory(prefixes, exact);
        let claim = |_: &[String]| {
            let indexed = docs.indexed_paths(prefixes)?;
            docs.try_claim(prefixes, &indexed)
        };
        let admitted = self
            .gate
            .admit_mutation(op, expected, cutoff, inventory, claim)
            .await
            .map_err(|error| match filter.check_prefixes(prefixes) {
                Err(coverage) if self.gate.admitted(op) == Some(expected) => coverage.refused(),
                _ => error,
            })?;
        Ok(MutationPaths {
            keys: admitted.keys,
            _claim: admitted.claim,
            lease: admitted.lease,
        })
    }
}

#[cfg(test)]
impl TenantWorkspace {
    /// A test state's tenant over `root`, a row of `library`: an empty cell,
    /// a gate open at once, as a tenant's opens once its records are loaded,
    /// registries of its own over that gate, no provisional folder, no
    /// reopen owed and no host.
    pub(crate) fn test_empty(library: Library, root: PathBuf) -> Self {
        let gate = PathGate::enabled();
        Self {
            cell: Arc::default(),
            root,
            library,
            docs: Arc::new(doc_sessions::DocRegistry::with_gate(Arc::clone(&gate))),
            scenes: Arc::new(scene_sessions::SceneRegistry::with_gate(Arc::clone(&gate))),
            gate,
            provisional: Arc::default(),
            recovery: Arc::default(),
            reopen_owed: Arc::default(),
            scope: chan_library::UnserveScope::Unsupported,
        }
    }

    /// This tenant over `cell` in place of its own, every other part shared:
    /// what a test state takes to share the cell of a tenant a test built
    /// apart, so the two tenants' views of the cell are one.
    pub(crate) fn test_with_cell(&self, cell: TestCell) -> Self {
        Self {
            cell: cell.0,
            ..self.clone()
        }
    }

    /// This tenant over a cell that holds `workspace` and `indexer`, every
    /// other part shared: what a test state over an open workspace takes,
    /// with an indexer that listens and reports on the state's channels.
    pub(crate) fn test_with_workspace(
        &self,
        workspace: Arc<Workspace>,
        indexer: Arc<indexer::Indexer>,
    ) -> Self {
        self.test_with_cell(TestCell::filled(workspace, indexer))
    }

    /// This tenant over `docs` in place of its own document registry, every
    /// other part shared: what a test state takes when it swaps its
    /// registry for one its fixture built, so every route meets that one.
    pub(crate) fn test_with_docs(&self, docs: Arc<doc_sessions::DocRegistry>) -> Self {
        Self {
            docs,
            ..self.clone()
        }
    }

    /// This tenant in `scope` in place of its own, every other part shared:
    /// what a test state takes when it gives itself a host, so every route
    /// that asks the tenant meets that one.
    pub(crate) fn test_with_scope(&self, scope: chan_library::UnserveScope) -> Self {
        Self {
            scope,
            ..self.clone()
        }
    }
}

/// Reads of a tenant's parts for tests outside this module tree, which
/// cannot name its fields. Each answers what the tenant holds; none hands
/// out its cell, a guard over the cell or a lease.
#[cfg(test)]
impl TenantWorkspace {
    /// The workspace the cell holds, as [`Self::snapshot`] answers it.
    pub(crate) fn test_workspace(&self) -> Result<Arc<Workspace>, StateAccessError> {
        Ok(self.snapshot()?.0)
    }

    /// The workspace and the indexer the cell holds, the pair
    /// [`Self::snapshot`] answers.
    pub(crate) fn test_snapshot(
        &self,
    ) -> Result<(Arc<Workspace>, Arc<indexer::Indexer>), StateAccessError> {
        self.snapshot()
    }

    /// The tenant's gate.
    pub(crate) fn test_gate(&self) -> &Arc<PathGate> {
        &self.gate
    }

    /// The tenant's document registry.
    pub(crate) fn test_docs(&self) -> &Arc<doc_sessions::DocRegistry> {
        &self.docs
    }

    /// The tenant's drawing registry.
    pub(crate) fn test_scenes(&self) -> &Arc<scene_sessions::SceneRegistry> {
        &self.scenes
    }

    /// The root the tenant was built over.
    pub(crate) fn test_root(&self) -> &PathBuf {
        &self.root
    }

    /// The registry the tenant's workspace is a row of.
    pub(crate) fn test_library(&self) -> &Library {
        &self.library
    }

    /// The scope the tenant is served in.
    pub(crate) fn test_scope(&self) -> &chan_library::UnserveScope {
        &self.scope
    }
}

#[cfg(test)]
impl TenantWorkspace {
    /// The tenant's cell, as a test outside this module tree holds it
    /// ([`TestCell`]).
    pub(crate) fn test_cell(&self) -> TestCell {
        TestCell(Arc::clone(&self.cell))
    }
}

/// A tenant's cell as a test outside this module tree holds it: it answers
/// what the test asks of the cell and takes the holds a storage reset or a
/// metadata import takes, and hands out neither the cell nor what it holds,
/// only a workspace and guards of its own. Clones are one cell.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestCell(Arc<WorkspaceCellLock>);

#[cfg(test)]
impl TestCell {
    /// A cell that holds `workspace` and `indexer`.
    fn filled(workspace: Arc<Workspace>, indexer: Arc<indexer::Indexer>) -> Self {
        Self(Arc::new(RwLock::new(Some(WorkspaceCell {
            workspace,
            watch_handle: None,
            indexer,
        }))))
    }

    /// A cell that holds no workspace.
    #[cfg(unix)]
    pub(crate) fn empty() -> Self {
        Self(Arc::default())
    }

    /// A cell that holds `workspace` and an indexer that does nothing
    /// ([`indexer::Indexer::test_inert`]).
    #[cfg(unix)]
    pub(crate) fn holding(workspace: Arc<Workspace>) -> Self {
        Self::filled(workspace, Arc::new(indexer::Indexer::test_inert()))
    }

    /// The workspace the cell holds. A test reads it while nothing else
    /// holds the cell, so a held or an empty cell fails the test.
    #[cfg(unix)]
    pub(crate) fn workspace(&self) -> Arc<Workspace> {
        self.0
            .try_read()
            .expect("a free cell")
            .as_ref()
            .expect("a filled cell")
            .workspace
            .clone()
    }

    /// Whether a look at the cell that does not wait fails, as it does while
    /// a writer holds the cell: what a handler answers busy to.
    #[cfg(unix)]
    pub(crate) fn is_held(&self) -> bool {
        self.0.try_read().is_err()
    }

    /// Whether nothing holds the cell, neither a reader nor a writer.
    pub(crate) fn is_free(&self) -> bool {
        self.0.try_write().is_ok()
    }

    /// Whether the cell holds no workspace. A test asks while no writer
    /// holds the cell, so a held cell fails the test.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.try_read().expect("a cell no writer holds").is_none()
    }

    /// The cell's write guard, waited for in async code and held, across
    /// awaits too, until it drops, as a reset or an import holds it.
    pub(crate) async fn write_owned(&self) -> TestCellWriteOwned {
        TestCellWriteOwned {
            _guard: Arc::clone(&self.0).write_owned().await,
        }
    }

    /// The cell's write guard, waited for on the calling thread, which runs
    /// no async code: what a test's own thread holds beside the runtime the
    /// test runs on.
    pub(crate) fn blocking_write(&self) -> TestCellWrite<'_> {
        TestCellWrite {
            _guard: self.0.blocking_write(),
        }
    }

    /// The cell's write guard, held on a thread of its own until the
    /// returned hold drops ([`doc_sessions::held_cell::hold`]).
    pub(crate) fn hold(&self) -> doc_sessions::held_cell::Hold {
        doc_sessions::held_cell::hold(&self.0)
    }

    /// Take what the cell holds and stop it, its indexer cancelled and its
    /// workspace's open recovery stopped, so a test's tenant lets its
    /// workspace go.
    pub(crate) async fn clear(&self) {
        if let Some(cell) = self.0.write().await.take() {
            cell.indexer.cancel();
            cell.workspace.stop_open_recovery();
        }
    }
}

/// A [`TestCell`]'s write guard taken on a test's own thread
/// ([`TestCell::blocking_write`]): the cell is held until it drops.
#[cfg(test)]
pub(crate) struct TestCellWrite<'a> {
    _guard: tokio::sync::RwLockWriteGuard<'a, Option<WorkspaceCell>>,
}

/// A [`TestCell`]'s write guard held across awaits
/// ([`TestCell::write_owned`]): the cell is held until it drops.
#[cfg(test)]
pub(crate) struct TestCellWriteOwned {
    _guard: OwnedRwLockWriteGuard<Option<WorkspaceCell>>,
}

/// Run `operation` as a top-level operation: an HTTP request, a socket after
/// its upgrade, a flusher tick, a reconciler event, a load of records, a
/// control request. In tests it counts the leases the operation holds;
/// outside tests it is `operation` itself.
pub(crate) fn top_level<F: Future>(operation: F) -> impl Future<Output = F::Output> {
    #[cfg(test)]
    let operation = detector::fresh(witness::origin(), operation);
    operation
}

/// Run `owner`, a task the current operation spawns to own part of its work,
/// as part of that operation: in tests it takes the operation's count of
/// leases with it, and a task with no operation to carry fails here.
pub(in crate::path_gate) fn carry<F: Future>(owner: F) -> impl Future<Output = F::Output> {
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
pub(in crate::path_gate) fn entry<F: Future>(operation: F) -> impl Future<Output = F::Output> {
    #[cfg(test)]
    let operation = detector::SCOPE.scope(detector::entered(), operation);
    operation
}

/// [`entry`], for a registry entry that runs to its end without an await:
/// the reaper's pass.
pub(in crate::path_gate) fn entry_now<T>(operation: impl FnOnce() -> T) -> T {
    #[cfg(test)]
    let operation = || detector::SCOPE.sync_scope(detector::entered(), operation);
    operation()
}

/// The tests' count of the leases an operation holds.
#[cfg(test)]
mod detector {
    use super::witness::Origin;
    use std::fmt::Debug;
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// The root fence's admission, as the checks name it.
    #[derive(Debug)]
    pub(super) struct Root;

    #[derive(Default)]
    pub(super) struct Scope {
        depth: Arc<AtomicUsize>,
        origin: Mutex<Option<Origin>>,
    }

    impl Scope {
        pub(super) fn origin(&self) -> Option<Origin> {
            *self.origin.lock().unwrap()
        }

        pub(super) fn set_origin(&self, origin: Option<Origin>) {
            *self.origin.lock().unwrap() = origin;
        }
    }

    tokio::task_local! {
        pub(super) static SCOPE: Arc<Scope>;
    }

    pub(super) fn current() -> Option<Arc<Scope>> {
        SCOPE.try_with(Arc::clone).ok()
    }

    /// A link rewrite visits each candidate in a fresh operation after
    /// the rename has let go of its leases. The request still owns it.
    pub(super) fn fresh<F: Future>(
        origin: Option<Origin>,
        operation: F,
    ) -> impl Future<Output = F::Output> {
        let scope = Scope {
            origin: Mutex::new(origin),
            ..Scope::default()
        };
        SCOPE.scope(Arc::new(scope), operation)
    }

    /// The operation's count, read before an admission takes anything: an
    /// admission with none to read is missing its instrumentation.
    pub(super) fn scoped(op: impl Debug) -> Arc<AtomicUsize> {
        let Some(scope) = current() else {
            panic!(
                "a {op:?} admission ran with no operation scope: its entry needs \
                 path_gate::top_level and its spawn path_gate::carry"
            );
        };
        Arc::clone(&scope.depth)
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
    pub(super) fn entered() -> Arc<Scope> {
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
    use std::sync::mpsc;

    use super::*;
    use crate::state::test_support::make_test_state;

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

    /// The two lengths every admission is paced by, read as numbers. A test
    /// that advances its clock by a constant follows a changed value; this
    /// one does not.
    #[test]
    fn the_admission_wait_and_the_retry_pace_are_pinned_as_numbers() {
        assert_eq!(
            (ADMISSION_WAIT, RETRY_PACE),
            (Duration::from_secs(1), Duration::from_millis(10))
        );
    }

    /// Admissions on disjoint keys hold together; one key admits one holder
    /// at a time, the next once the first lets go. A lease holds the tree
    /// shared until it drops.
    #[tokio::test(start_paused = true)]
    async fn disjoint_keys_admit_together_and_one_key_admits_one_holder() {
        let gate = PathGate::enabled();
        let a = top_level(gate.admit(Op::Write, gate.test_generation(), keys(&["a.md"]), None))
            .await
            .expect("a free key admits");
        let b = top_level(gate.admit(Op::Write, gate.test_generation(), keys(&["b.md"]), None))
            .await
            .expect("a disjoint key admits beside it");
        assert_eq!((a.keys(), b.keys()), (vec!["a.md"], vec!["b.md"]));
        assert!(!gate.test_tree_free(), "a lease holds the tree");

        let waiter = tokio::spawn(top_level({
            let gate = Arc::clone(&gate);
            async move {
                gate.admit(Op::Read, gate.test_generation(), keys(&["a.md"]), None)
                    .await
            }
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
                    gate.admit(Op::Move, gate.test_generation(), given, None)
                        .await
                        .map(drop)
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
            top_level(gate.admit(
                Op::Write,
                gate.test_generation(),
                keys(&["b.md", "a.md"]),
                None,
            )),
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
        let answer =
            top_level(gate.admit(Op::Write, gate.test_generation(), keys(&["a.md"]), None)).await;
        assert!(matches!(answer, Err(Busy)), "a held tree answers busy");
        assert_eq!(start.elapsed(), ADMISSION_WAIT);
        assert_eq!(
            gate.test_keys_in_use(),
            0,
            "no key is taken before the tree"
        );
        drop(tree);
        assert!(
            top_level(gate.admit(Op::Write, gate.test_generation(), keys(&["a.md"]), None))
                .await
                .is_ok()
        );
    }

    /// A fence over a key refuses the admission on each attempt, paced on
    /// the retry cadence until the deadline: at least two attempts and at
    /// most one per tick. A caller's earlier cutoff ends it at the cutoff,
    /// and a lowered fence admits.
    #[tokio::test(start_paused = true)]
    async fn a_fence_over_a_key_refuses_on_a_paced_retry_until_the_deadline() {
        let gate = PathGate::enabled();
        assert!(gate.fences().try_raise(&keys(&["notes"])).is_some());
        let attempts = AtomicUsize::new(0);
        let plan = || {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
            assert!(attempt <= 101, "attempt {attempt}: the retry is not paced");
            Ok::<_, Infallible>(keys(&["notes/a.md"]))
        };
        let start = Instant::now();
        let answer =
            top_level(
                gate.admit_fenced(Op::Read, gate.test_generation(), None, plan, |_| {
                    Ok(Some(()))
                }),
            )
            .await;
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
        let answer = top_level(gate.admit(
            Op::Read,
            gate.test_generation(),
            keys(&["notes/b.md"]),
            Some(cutoff),
        ))
        .await;
        assert!(matches!(answer, Err(Busy)));
        assert_eq!(
            start.elapsed(),
            Duration::from_millis(250),
            "the cutoff ends it"
        );

        gate.fences().lower(&keys(&["notes"]));
        assert!(top_level(gate.admit(
            Op::Read,
            gate.test_generation(),
            keys(&["notes/a.md"]),
            None
        ))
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
        let answer =
            top_level(gate.admit(Op::Attach, gate.test_generation(), keys(&["a.md"]), None)).await;
        assert!(matches!(answer, Err(Busy)), "a closed gate refuses");
        assert_eq!(start.elapsed(), Duration::ZERO, "at once");
        assert!(
            top_level(async { gate.try_admit(Op::Reap, gate.test_generation(), "a.md") })
                .await
                .is_none()
        );
        let lease =
            top_level(gate.admit(Op::Recover, gate.test_generation(), keys(&["a.md"]), None))
                .await
                .expect("recovery admits through a closed gate");
        assert_eq!(
            (lease.op(), lease.keys(), lease.generation()),
            (Op::Recover, vec!["a.md"], 0)
        );
        drop(lease);

        gate.enable();
        assert!(
            top_level(gate.admit(Op::Attach, gate.test_generation(), keys(&["a.md"]), None))
                .await
                .is_ok()
        );
        assert!(
            top_level(async { gate.try_admit(Op::Reap, gate.test_generation(), "a.md") })
                .await
                .is_some()
        );
    }

    /// An admission outside any operation's scope is missing its
    /// instrumentation.
    #[tokio::test]
    #[should_panic(expected = "admission ran with no operation scope")]
    async fn an_admission_with_no_operation_scope_fails() {
        let gate = PathGate::enabled();
        let _ = gate
            .admit(Op::Read, gate.test_generation(), keys(&["a.md"]), None)
            .await;
    }

    /// A registry entry is an operation of its own only for a bare test body:
    /// the same call from a spawned task with no operation fails as an
    /// admission with none does.
    #[tokio::test]
    async fn a_registry_entry_opens_an_operation_only_for_a_bare_test_body() {
        let registry = Arc::new(crate::path_gate::doc_sessions::DocRegistry::new());
        let generation = registry.gate().test_generation();
        assert!(
            registry.http_read("a.md", None, generation).await.is_ok(),
            "a bare test body is an operation of its own"
        );
        let spawned = tokio::spawn({
            let registry = Arc::clone(&registry);
            async move { registry.http_read("a.md", None, generation).await.map(drop) }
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
            let _held = gate
                .admit(Op::Write, gate.test_generation(), keys(&["a.md"]), None)
                .await;
            let _ = gate
                .admit(Op::Read, gate.test_generation(), keys(&["a.md"]), None)
                .await;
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
            let held = gate
                .admit(Op::Write, gate.test_generation(), keys(&["a.md"]), None)
                .await;
            let owner = tokio::spawn(carry({
                let gate = Arc::clone(&gate);
                async move {
                    gate.admit(Op::Read, gate.test_generation(), keys(&["b.md"]), None)
                        .await
                        .map(drop)
                }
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
                async move {
                    gate.admit(Op::Read, gate.test_generation(), keys(&["c.md"]), None)
                        .await
                        .map(drop)
                }
            }));
            until_users(&gate, "c.md", 2).await;
            let held = gate
                .admit(Op::Write, gate.test_generation(), keys(&["d.md"]), None)
                .await;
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
                .admit(Op::Write, gate.test_generation(), keys(&["a.md"]), None)
                .await
                .expect("admitted");
            std::thread::spawn(move || drop(lease)).join().unwrap();
            let again = gate
                .admit(Op::Write, gate.test_generation(), keys(&["a.md"]), None)
                .await;
            assert!(again.is_ok(), "the operation holds no lease once it drops");

            let (go, went) = tokio::sync::oneshot::channel::<()>();
            let owner = tokio::spawn(carry({
                let gate = Arc::clone(&gate);
                async move {
                    let _ = went.await;
                    gate.admit(Op::Read, gate.test_generation(), keys(&["b.md"]), None)
                        .await
                        .map(drop)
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
        let _ = gate.try_admit(Op::Flush, gate.test_generation(), "a.md");
    }

    /// A lease taken without waiting counts in its operation: an admission
    /// that waits, or a root fence, made while the operation holds one fails
    /// at its start as a nested admission does, and the same admission is
    /// admitted once the lease has dropped.
    #[tokio::test(start_paused = true)]
    async fn an_admission_that_waits_beside_its_operations_try_lease_fails() {
        let gate = PathGate::enabled();
        top_level(async {
            let tried = gate
                .try_admit(Op::Flush, gate.test_generation(), "a.md")
                .expect("a free path");
            let waits = || {
                let gate = Arc::clone(&gate);
                tokio::spawn(carry(async move {
                    gate.admit(Op::Write, gate.test_generation(), keys(&["b.md"]), None)
                        .await
                        .map(drop)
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
                async move { gate.fence(None, None).await.map(drop) }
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
            let tried = gate
                .try_admit(Op::Flush, gate.test_generation(), "a.md")
                .expect("a free path");
            let share = tried.share();
            drop(tried);
            std::thread::spawn(move || drop(share)).join().unwrap();
            let again = gate
                .admit(Op::Write, gate.test_generation(), keys(&["a.md"]), None)
                .await;
            assert!(
                again.is_ok(),
                "the operation holds no lease once its try lease drops"
            );
            drop(again);
            let owner = tokio::spawn(carry({
                let gate = Arc::clone(&gate);
                async move {
                    gate.admit(Op::Read, gate.test_generation(), keys(&["b.md"]), None)
                        .await
                        .map(drop)
                }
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
        let lease = top_level(gate.admit(
            Op::Delete,
            gate.test_generation(),
            keys(&["a.md", "b.md"]),
            None,
        ))
        .await
        .expect("admitted");
        let theirs =
            top_level(other.admit(Op::Delete, other.test_generation(), keys(&["a.md"]), None))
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
        let fence = top_level(gate.fence(None, None))
            .await
            .expect("a free tree");
        assert_eq!(start.elapsed(), Duration::ZERO, "at once");
        assert_eq!(gate.test_attempts() - before, 1, "in one attempt");
        assert!(!gate.test_tree_free(), "the fence holds the tree");
        drop(fence);

        let held = top_level(gate.admit(Op::Write, gate.test_generation(), keys(&["a.md"]), None))
            .await
            .expect("admitted");
        let before = gate.test_attempts();
        let start = Instant::now();
        let fencing = tokio::spawn(top_level({
            let gate = Arc::clone(&gate);
            async move { gate.fence(None, None).await.map(drop) }
        }));
        // A shared admission made while the fence tries, a few of its ticks
        // in, is admitted at once.
        tokio::time::sleep(RETRY_PACE * 3 + RETRY_PACE / 2).await;
        let asked = Instant::now();
        let beside = top_level(gate.admit(Op::Read, gate.test_generation(), keys(&["b.md"]), None))
            .await
            .expect("a shared admission beside a fence that tries");
        assert_eq!(asked.elapsed(), Duration::ZERO, "admitted at once");
        drop(beside);
        assert_eq!(fencing.await.unwrap(), Err(FenceRefused::Busy));
        assert_eq!(start.elapsed(), ADMISSION_WAIT, "busy at its deadline");
        let made = gate.test_attempts() - before - 1;
        assert!((2..=101).contains(&made), "{made} attempts in a second");
        assert_eq!(gate.test_users("a.md"), 1, "the lease is as it was");

        drop(held);
        let start = Instant::now();
        assert!(top_level(gate.fence(None, None)).await.is_ok());
        assert_eq!(start.elapsed(), Duration::ZERO, "once the tree is free");
    }

    /// A root fence closes the gate to ordinary admissions and begins a new
    /// generation; lifecycle work is admitted meanwhile, in the new one. A
    /// second fence opens the gate, and ordinary work is admitted in the new
    /// generation.
    #[tokio::test(start_paused = true)]
    async fn a_root_fence_closes_the_gate_into_a_new_generation_and_opens_it() {
        let gate = PathGate::enabled();
        let fence = top_level(gate.fence(None, None))
            .await
            .expect("a free tree");
        fence.close();
        drop(fence);
        assert_eq!((gate.test_open(), gate.test_generation()), (false, 1));
        let start = Instant::now();
        let refused =
            top_level(gate.admit(Op::Write, gate.test_generation(), keys(&["a.md"]), None)).await;
        assert!(matches!(refused, Err(Busy)), "ordinary work is refused");
        assert_eq!(start.elapsed(), Duration::ZERO, "at once");
        let closing =
            top_level(gate.admit(Op::Close, gate.test_generation(), keys(&["a.md"]), None))
                .await
                .expect("lifecycle work is admitted");
        assert_eq!(closing.generation(), 1);
        drop(closing);

        let fence = top_level(gate.fence(None, None))
            .await
            .expect("a free tree");
        fence.open();
        drop(fence);
        let lease = top_level(gate.admit(Op::Write, gate.test_generation(), keys(&["a.md"]), None))
            .await
            .expect("ordinary work is admitted again");
        assert_eq!(lease.generation(), 1, "in the new generation");
    }

    /// An admission is made in the generation read at its call: one whose
    /// generation changed by the time it held everything is refused busy,
    /// holding nothing, and the next is admitted in the new generation.
    #[tokio::test(start_paused = true)]
    async fn an_admission_whose_generation_changed_before_it_held_everything_is_refused() {
        let gate = PathGate::enabled();
        let plan = || Ok::<_, Infallible>(keys(&["a.md"]));
        let fence = |_: &[String]| {
            gate.test_advance_generation();
            Ok(Some(()))
        };
        let answer =
            top_level(gate.admit_fenced(Op::Write, gate.test_generation(), None, plan, fence))
                .await;
        assert!(matches!(answer, Err(Refused::Busy)), "a changed generation");
        assert_eq!(gate.test_keys_in_use(), 0);
        assert!(gate.test_tree_free());
        let lease = top_level(gate.admit(Op::Write, gate.test_generation(), keys(&["a.md"]), None))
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
                top_level(gate.admit(
                    Op::Write,
                    gate.test_generation(),
                    keys(&["a.md"]),
                    Some(cutoff),
                ))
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
        assert!(
            top_level(gate.admit(Op::Write, gate.test_generation(), keys(&["a.md"]), None))
                .await
                .is_ok()
        );
    }

    /// An admission judges its generation as soon as it holds the tree,
    /// before its keys and its fence step: one that waited for the tree while
    /// a root fence closed the gate into a new generation and opened it again
    /// is refused busy, its fence step never run, holding nothing.
    #[tokio::test(start_paused = true)]
    async fn an_admission_that_waited_for_the_tree_across_a_new_generation_runs_no_fence_step() {
        let gate = PathGate::enabled();
        let root = top_level(gate.fence(None, None))
            .await
            .expect("a free tree");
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
                gate.admit_fenced(Op::Write, gate.test_generation(), None, plan, fence)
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

    /// An admission is made in the generation its caller hands it: one for
    /// a generation the gate has left answers busy at its start, before any
    /// attempt, whatever it admits. It takes neither the tree nor a key, its
    /// plan, inventory and claim are never asked, and the gate records no
    /// admission. The present generation admits.
    #[tokio::test(start_paused = true)]
    async fn an_admission_for_a_generation_the_gate_left_is_refused_with_no_attempt() {
        let gate = PathGate::enabled();
        let left = gate.test_generation();
        gate.test_advance_generation();
        let (start, before) = (Instant::now(), gate.test_attempts());
        let admit = top_level(gate.admit(Op::Write, left, keys(&["a.md"]), None))
            .await
            .map(drop);
        let planned = AtomicUsize::new(0);
        let plan = || {
            planned.fetch_add(1, Ordering::SeqCst);
            Ok::<_, Infallible>(keys(&["a.md"]))
        };
        let fenced = top_level(gate.admit_fenced(Op::Write, left, None, plan, |_| Ok(Some(()))))
            .await
            .map(drop);
        let (calls, claims) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let mutation = top_level(gate.admit_mutation(
            Op::Delete,
            left,
            None,
            inventory(&[Ok(PLANNED)], &calls),
            claim(&gate, &claims),
        ))
        .await
        .map(drop);
        assert_eq!(
            (
                admit,
                matches!(fenced, Err(Refused::Busy)),
                matches!(mutation, Err(Refused::Busy)),
                gate.test_attempts() - before,
                start.elapsed(),
                (
                    planned.load(Ordering::SeqCst),
                    calls.load(Ordering::SeqCst),
                    claims.load(Ordering::SeqCst),
                ),
                holds_nothing(&gate),
                gate.test_witness().admissions().is_empty(),
            ),
            (
                Err(Busy),
                true,
                true,
                0,
                Duration::ZERO,
                (0, 0, 0),
                true,
                true
            ),
            "(the admission's answer, the fenced one refused busy, the mutation refused busy, the \
             attempts made, the time taken, (plans, inventories, claims) asked, nothing held, no \
             admission recorded)"
        );
        let lease = top_level(gate.admit(Op::Write, left + 1, keys(&["a.md"]), None))
            .await
            .expect("the present generation admits");
        assert_eq!(lease.generation(), left + 1);
    }

    /// A try is made in the generation its caller hands it: for one the gate
    /// has left, or one it has not begun, it answers None with the tree let
    /// go, no key taken and no admission recorded; for the present one it
    /// admits, in that generation.
    #[tokio::test(start_paused = true)]
    async fn a_try_admission_for_another_generation_answers_none() {
        let gate = PathGate::enabled();
        let left = gate.test_generation();
        gate.test_advance_generation();
        let present = gate.test_generation();
        let refused = top_level(async {
            (
                gate.try_admit(Op::Flush, left, "a.md").is_none(),
                gate.try_admit(Op::Flush, present + 1, "a.md").is_none(),
            )
        })
        .await;
        assert_eq!(
            (
                refused,
                holds_nothing(&gate),
                gate.test_witness().admissions().is_empty(),
            ),
            ((true, true), true, true),
            "((none for the generation left, none for one not begun), nothing held, no admission \
             recorded)"
        );
        let lease = top_level(async { gate.try_admit(Op::Flush, present, "a.md") })
            .await
            .expect("the present generation admits");
        assert_eq!((lease.generation(), lease.keys()), (present, vec!["a.md"]));
    }

    /// A root fence asked for a generation compares it with the gate's under
    /// its first hold of the tree, before it looks at the fences: for one the
    /// gate has left it is stale at once, the tree let go and the gate's life
    /// as it was, and beside a raised fence it is stale at once too, not busy
    /// at its deadline. Asked for none, or for the present generation, it is
    /// had.
    #[tokio::test(start_paused = true)]
    async fn a_root_fence_for_another_generation_is_stale_and_leaves_the_tree_free() {
        let gate = PathGate::enabled();
        let left = gate.test_generation();
        gate.test_advance_generation();
        let present = gate.test_generation();
        let start = Instant::now();
        let stale = top_level(gate.fence(Some(left), None)).await.map(drop);
        let alone = (
            stale,
            start.elapsed(),
            gate.test_tree_free(),
            gate.test_open(),
            gate.test_generation(),
        );

        assert!(
            gate.fences().try_raise(&keys(&["notes"])).is_some(),
            "fixture: a raised fence"
        );
        let start = Instant::now();
        let stale = top_level(gate.fence(Some(left), None)).await.map(drop);
        let beside = (stale, start.elapsed(), gate.test_tree_free());
        gate.fences().lower(&keys(&["notes"]));

        let unasked = top_level(gate.fence(None, None)).await.map(drop);
        let asked = top_level(gate.fence(Some(present), None)).await.map(drop);
        assert_eq!(
            (alone, beside, unasked, asked),
            (
                (
                    Err(FenceRefused::Stale),
                    Duration::ZERO,
                    true,
                    true,
                    present
                ),
                (Err(FenceRefused::Stale), Duration::ZERO, true),
                Ok(()),
                Ok(())
            ),
            "((the answer, the time, the tree free, the gate open, its generation) for a \
             generation left, (the answer, the time, the tree free) beside a raised fence, the \
             answer asked for none, the answer asked for the present one)"
        );
    }

    /// A root fence's close answers the generation it begins: the one its
    /// owner hands its own work, which is admitted in it through the closed
    /// gate.
    #[tokio::test(start_paused = true)]
    async fn a_root_fences_close_answers_the_generation_it_begins() {
        let gate = PathGate::enabled();
        let left = gate.test_generation();
        let fence = top_level(gate.fence(Some(left), None))
            .await
            .expect("a free tree");
        let began = fence.close();
        drop(fence);
        let closing = top_level(gate.admit(Op::Close, began, keys(&["a.md"]), None))
            .await
            .expect("the owner's work is admitted in the generation its close began");
        assert_eq!(
            (began, gate.test_generation(), closing.generation()),
            (left + 1, left + 1, left + 1),
            "(the generation the close answers, the gate's, the owner's lease's)"
        );
    }

    /// The gate is open in its present generation and in no other, and in
    /// none once it is closed.
    #[test]
    fn the_gates_open_in_is_open_in_its_generation_only() {
        let gate = PathGate::enabled();
        gate.test_advance_generation();
        let present = gate.test_generation();
        let open = (
            gate.open_in(present),
            gate.open_in(present - 1),
            gate.open_in(present + 1),
        );
        gate.test_close();
        assert_eq!(
            (open, gate.open_in(present)),
            ((true, false, false), false),
            "((open in the present generation, in the one before, in the next), open in the \
             present one once closed)"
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
        let (lease, ()) =
            top_level(gate.admit_fenced(Op::Delete, gate.test_generation(), None, plan, fence))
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
        let answer =
            top_level(gate.admit_fenced(Op::Delete, gate.test_generation(), None, plan, fence))
                .await;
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

    /// A fake claim: the fence at `notes` and its owner, lowered when it
    /// drops.
    struct Claimed(Arc<Fences>, FenceOwner);

    impl Drop for Claimed {
        fn drop(&mut self) {
            self.0.lower(&keys(&["notes"]));
        }
    }

    impl OwnedFences for Claimed {
        fn owner(&self) -> FenceOwner {
            self.1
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
                .map(|owner| Claimed(Arc::clone(gate.fences()), owner)))
        }
    }

    /// Whether `gate` holds nothing: no key, no fence, not the tree.
    fn holds_nothing(gate: &PathGate) -> bool {
        gate.test_keys_in_use() == 0 && gate.fences().is_empty() && gate.test_tree_free()
    }

    #[tokio::test(start_paused = true)]
    async fn a_filter_change_undoes_the_tentative_claim_before_retrying() {
        use moves::filter::Coverage;

        let gate = PathGate::enabled();
        let generation = gate.generation();
        let attempts = AtomicUsize::new(0);
        let answer = top_level(gate.admit_fenced(
            Op::Move,
            generation,
            None,
            || Ok(keys(&["notes"])),
            |keys| {
                let taken = claim(&gate, &attempts)(keys)?;
                assert!(taken.is_some());
                gate.filter.replace(generation, Vec::new(), None);
                Ok::<_, &'static str>(taken)
            },
        ))
        .await;
        assert!(matches!(answer, Err(Refused::Busy)));
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert!(holds_nothing(&gate));

        let held = vec![("notes".into(), Coverage::Held("move".into()))];
        assert!(gate.filter.replace(generation, held, None));
        let answer = top_level(gate.admit_fenced(
            Op::Attach,
            generation,
            None,
            || Ok(keys(&["notes/a"])),
            claim(&gate, &attempts),
        ))
        .await;
        assert!(matches!(answer, Err(Refused::Held(id)) if id == "move"));
        assert!(
            top_level(async { gate.try_admit(Op::Flush, generation, "notes/a") })
                .await
                .is_none()
        );
        assert!(
            top_level(async { gate.try_admit(Op::Flush, generation, "notess") })
                .await
                .is_some()
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert!(holds_nothing(&gate));
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_armed_at_an_admission_grants_nothing_and_holds_nothing() {
        let gate = PathGate::enabled();
        let generation = gate.test_generation();
        let log = gate.test_witness();
        let admit = || top_level(gate.admit(Op::Read, generation, keys(&["a.md"]), None));
        let tried = || top_level(async { gate.try_admit(Op::Read, generation, "a.md") });

        log.refuse_admissions(2, Some(1));
        drop(admit().await.unwrap());
        assert!(admit().await.is_err());
        assert!(holds_nothing(&gate));
        assert_eq!(log.admissions().len(), 1);
        drop(admit().await.unwrap());

        let before = log.admissions();
        log.refuse_admissions(1, None);
        assert!(admit().await.is_err());
        let fenced = top_level(gate.admit_fenced(
            Op::Read,
            generation,
            None,
            || Ok::<_, Infallible>(keys(&["a.md"])),
            |_| Ok(Some(())),
        ))
        .await;
        assert!(matches!(fenced, Err(Refused::Busy)));
        let (calls, claims) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let mutation = top_level(gate.admit_mutation(
            Op::Move,
            generation,
            None,
            inventory(&[Ok(ADDED)], &calls),
            claim(&gate, &claims),
        ))
        .await;
        assert!(matches!(mutation, Err(Refused::Busy)));
        assert_eq!(claims.load(Ordering::SeqCst), 1);
        assert!(holds_nothing(&gate));
        assert_eq!(log.admissions(), before);

        for count in [Some(1), None] {
            let before = log.admissions();
            log.refuse_admissions(1, count);
            for _ in 0..count.unwrap_or(2) {
                assert!(tried().await.is_none());
                assert!(holds_nothing(&gate));
                assert_eq!(log.admissions(), before);
            }
            if count.is_none() {
                log.stop_refusing();
            }
            drop(tried().await.unwrap());

            let fenced = turned(&gate, PLANNED).await;
            let before = log.admissions();
            log.refuse_admissions(1, count);
            for _ in 0..count.unwrap_or(2) {
                assert!(top_level(fenced.reenter_exclusive(Op::Move, None))
                    .await
                    .is_err());
                assert!(holds_no_lease(&gate));
                assert!(gate.fences().covers("notes"));
                assert_eq!(log.admissions(), before);
            }
            if count.is_none() {
                log.stop_refusing();
            }
            drop(
                top_level(fenced.reenter_exclusive(Op::Move, None))
                    .await
                    .unwrap(),
            );
            drop(fenced);
            assert!(holds_nothing(&gate));
        }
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
            gate.test_generation(),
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
            gate.test_generation(),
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
            gate.test_generation(),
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
                gate.test_generation(),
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
            gate.test_generation(),
            None,
            inventory(&[Ok(PLANNED)], &calls),
            |_: &[String]| Err::<Option<Claimed>, _>("no claim"),
        ))
        .await;
        assert!(matches!(answer, Err(Refused::Failed("no claim"))));
        assert!(holds_nothing(&gate), "a claim that fails");
    }

    /// How far from its start a mutation's cutoff is, where the test lets a
    /// lock go late.
    const LATE_CUTOFF: Duration = Duration::from_millis(90);

    /// A mutation of [`PLANNED`] with a cutoff [`LATE_CUTOFF`] from its
    /// start, made while the test holds `key`'s key, or the tree where
    /// `key` is None: polled once, so it waits there, then the clock is
    /// advanced by `late`, the holder lets go and the admission is polled
    /// again. A timeout polls its wait before its delay, so a lock let go
    /// meanwhile is had however late that poll is. Its answer, and the
    /// claims it made.
    async fn let_go_late(
        gate: &Arc<PathGate>,
        key: Option<&str>,
        late: Duration,
    ) -> (Result<Mutation<Claimed>, Refused<&'static str>>, usize) {
        let (calls, claims) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let tree = match key {
            None => Some(gate.test_hold_tree().await),
            Some(_) => None,
        };
        let held = match key {
            Some(key) => Some(gate.test_hold_key(key).await),
            None => None,
        };
        let start = Instant::now();
        let answer = {
            let mut admitting = std::pin::pin!(top_level(gate.admit_mutation(
                Op::Create,
                gate.test_generation(),
                Some(start + LATE_CUTOFF),
                inventory(&[Ok(PLANNED)], &calls),
                claim(gate, &claims),
            )));
            assert!(
                futures::poll!(admitting.as_mut()).is_pending(),
                "fixture: the mutation waits for what the test holds"
            );
            if let Some(key) = key {
                until_users(gate, key, 2).await;
            }
            tokio::time::advance(late).await;
            drop((tree, held));
            admitting.await
        };
        (answer, claims.load(Ordering::SeqCst))
    }

    /// A tree had only at or after the deadline, its wait polled after the
    /// tree was let go late, admits nothing: a mutation answers busy with no
    /// claim made and nothing held, the tree let go past its deadline and at
    /// it; a re-entry answers busy with its value's fence still raised, and
    /// is admitted when it asks again with the tree free.
    #[tokio::test(start_paused = true)]
    async fn a_tree_had_only_at_or_after_the_deadline_admits_nothing() {
        let mut mutations = Vec::new();
        for late in [Duration::from_millis(150), LATE_CUTOFF] {
            let gate = PathGate::enabled();
            let (answer, claims) = let_go_late(&gate, None, late).await;
            mutations.push((
                late,
                matches!(answer, Err(Refused::Busy)),
                claims,
                holds_nothing(&gate),
            ));
        }

        let gate = PathGate::enabled();
        let fenced = turned(&gate, PLANNED).await;
        let tree = gate.test_hold_tree().await;
        let start = Instant::now();
        let mut reentering = std::pin::pin!(top_level(
            fenced.reenter(Op::Move, Some(start + LATE_CUTOFF))
        ));
        let waiting = futures::poll!(reentering.as_mut()).is_pending();
        tokio::time::advance(Duration::from_millis(150)).await;
        drop(tree);
        let answer = reentering.await.map(drop);
        let reentry = (
            waiting,
            answer,
            holds_no_lease(&gate),
            gate.fences().covers("notes/a.md"),
        );
        let again = top_level(fenced.reenter(Op::Move, None)).await.map(drop);

        assert_eq!(
            (mutations, reentry, again),
            (
                vec![
                    (Duration::from_millis(150), true, 0, true),
                    (LATE_CUTOFF, true, 0, true),
                ],
                (true, Err(Busy), true, true),
                Ok(()),
            ),
            "((the clock advanced, busy, the claims made, nothing held) for each mutation, \
             (waiting for the tree, the answer, no lease held, the fence raised) for the \
             re-entry, the re-entry asked again with the tree free)"
        );
    }

    /// A last key had only after the deadline, its wait polled after the key
    /// was let go late, admits nothing: the mutation answers busy with no
    /// claim made, and the key it took first and the tree are let go.
    #[tokio::test(start_paused = true)]
    async fn a_last_key_had_only_after_the_deadline_admits_nothing() {
        let gate = PathGate::enabled();
        let (answer, claims) =
            let_go_late(&gate, Some("notes/a.md"), Duration::from_millis(150)).await;
        assert_eq!(
            (
                matches!(answer, Err(Refused::Busy)),
                claims,
                gate.test_users("notes"),
                gate.test_tree_free(),
            ),
            (true, 0, 0, true),
            "(busy, the claims made, the users of the key taken first, the tree free)"
        );
    }

    /// A tree or a last key let go before the deadline admits, however late
    /// it is let go: the mutation holds its keys and its fence, having
    /// claimed once, and lets both go when it drops.
    #[tokio::test(start_paused = true)]
    async fn a_tree_or_a_last_key_let_go_before_the_deadline_admits_with_its_claim() {
        let mut admitted = Vec::new();
        for key in [None, Some("notes/a.md")] {
            let gate = PathGate::enabled();
            let (answer, claims) =
                let_go_late(&gate, key, LATE_CUTOFF - Duration::from_millis(1)).await;
            let mutation = answer.ok();
            let holding = mutation.as_ref().map(|mutation| {
                (
                    mutation.keys.clone(),
                    gate.test_users("notes"),
                    gate.test_users("notes/a.md"),
                    gate.fences().covers("notes/a.md"),
                )
            });
            drop(mutation);
            admitted.push((key, holding, claims, holds_nothing(&gate)));
        }
        let holding = Some((keys(PLANNED), 1, 1, true));
        assert_eq!(
            admitted,
            vec![
                (None, holding.clone(), 1, true),
                (Some("notes/a.md"), holding, 1, true),
            ],
            "(the key let go or the tree, (the keys, the users of each, the fence raised) while \
             admitted, the claims made, nothing held once it drops)"
        );
    }

    /// A fence step's take that records, as it drops, the users of `a.md`'s
    /// key and whether the tree is free.
    struct Recorder<'a> {
        gate: &'a PathGate,
        record: &'a Mutex<Option<(usize, bool)>>,
    }

    impl Drop for Recorder<'_> {
        fn drop(&mut self) {
            *self.record.lock().unwrap() =
                Some((self.gate.test_users("a.md"), self.gate.test_tree_free()));
        }
    }

    /// A fence step that ends after the deadline admits nothing: its take
    /// is let go first, the keys and the tree still held, then the keys and
    /// the tree, and the admission answers busy holding nothing.
    #[tokio::test]
    async fn a_fence_step_that_ends_after_the_deadline_admits_nothing() {
        let gate = PathGate::enabled();
        let record = Mutex::new(None);
        let plan = || Ok::<_, Infallible>(keys(&["a.md"]));
        // On the real clock: the keys are had well inside the cutoff on a
        // loaded host, and the fence step ends well past it.
        let fence = |_: &[String]| {
            std::thread::sleep(Duration::from_millis(500));
            Ok(Some(Recorder {
                gate: &gate,
                record: &record,
            }))
        };
        let cutoff = Instant::now() + Duration::from_millis(250);
        let answer = top_level(gate.admit_fenced(
            Op::Write,
            gate.test_generation(),
            Some(cutoff),
            plan,
            fence,
        ))
        .await;
        let busy = matches!(answer, Err(Refused::Busy));
        drop(answer);
        assert_eq!(
            (busy, *record.lock().unwrap(), holds_nothing(&gate)),
            (true, Some((1, false)), true),
            "(busy, (the users of a.md's key, the tree free) as the take dropped, nothing held)"
        );
    }

    /// A root fence whose wait for its next try is polled only after its
    /// deadline, the tree let go meanwhile, answers busy holding nothing:
    /// each try after its first follows a look at the clock, with no await
    /// between. The tree let go before the deadline is had at the next try.
    #[tokio::test(start_paused = true)]
    async fn a_root_fence_polled_only_after_its_deadline_answers_busy() {
        let mut answers = Vec::new();
        for late in [Duration::from_millis(150), Duration::from_millis(50)] {
            let gate = PathGate::enabled();
            let tree = gate.test_hold_tree().await;
            let start = Instant::now();
            let mut fencing =
                std::pin::pin!(top_level(gate.fence(None, Some(start + LATE_CUTOFF))));
            let waiting = futures::poll!(fencing.as_mut()).is_pending();
            tokio::time::advance(late).await;
            drop(tree);
            let answer = fencing.await.map(drop);
            answers.push((late, waiting, answer, holds_nothing(&gate)));
        }
        assert_eq!(
            answers,
            vec![
                (
                    Duration::from_millis(150),
                    true,
                    Err(FenceRefused::Busy),
                    true
                ),
                (Duration::from_millis(50), true, Ok(()), true),
            ],
            "(the clock advanced, waiting for its next try, the answer, nothing held after)"
        );
    }

    /// The inventory of a mutation of `notes` that holds a path outside the
    /// prefix by its exact key alone.
    const WITH_EXACT: &[&str] = &["elsewhere.md", "notes", "notes/a.md"];

    /// A fenced value of the tenant's claims may drop on any thread and be
    /// shared with the work that re-enters it.
    const _: fn() = || {
        fn send_and_sync<T: Send + Sync>() {}
        send_and_sync::<Fenced<crate::path_gate::doc_sessions::Claim>>();
    };

    /// The re-entry of a fenced value of the tenant's claims may move between
    /// the runtime's threads while it waits. Checked by the compiler, never
    /// run.
    const _: fn(&Fenced<crate::path_gate::doc_sessions::Claim>) = |fenced| {
        fn send<T: Send>(_: T) {}
        send(fenced.reenter(Op::Move, None));
    };

    /// An exclusive lease may be owned by a job of the blocking pool and
    /// downgraded or dropped on its thread.
    const _: fn() = || {
        fn send_static<T: Send + 'static>() {}
        send_static::<ExclusiveLease>();
    };

    /// The exclusive re-entry of a fenced value of the tenant's claims may
    /// move between the runtime's threads while it waits for its next try.
    /// Checked by the compiler, never run.
    const _: fn(&Fenced<crate::path_gate::doc_sessions::Claim>) = |fenced| {
        fn send<T: Send>(_: T) {}
        send(fenced.reenter_exclusive(Op::Move, None));
    };

    /// A mutation of `notes` over the inventory `planned`, admitted at
    /// `gate` in an operation of its own and turned into its fenced state.
    async fn turned(gate: &Arc<PathGate>, planned: &[&str]) -> Fenced<Claimed> {
        let (calls, claims) = (AtomicUsize::new(0), AtomicUsize::new(0));
        top_level(gate.admit_mutation(
            Op::Move,
            gate.test_generation(),
            None,
            inventory(&[Ok(planned)], &calls),
            claim(gate, &claims),
        ))
        .await
        .expect("fixture: the mutation is admitted")
        .into_fenced()
    }

    /// Whether `gate` holds neither the tree nor a key: all a fenced value
    /// lets go of.
    fn holds_no_lease(gate: &PathGate) -> bool {
        gate.test_keys_in_use() == 0 && gate.test_tree_free()
    }

    #[test]
    fn fence_overlap_finds_descendants_past_punctuation_and_excludes_the_root() {
        let fences = Fences::default();
        let prefixes = keys(&["d-", "d.", "d/x/y"]);
        let owner = fences.try_raise(&prefixes).unwrap();
        assert!(!fences.covers("d"));
        assert!(fences.covers("d/x/y/z"));
        assert!(fences.try_raise(&keys(&["d"])).is_none());
        assert!(fences.try_raise(&keys(&["d/x"])).is_none());
        assert!(fences.try_raise(&keys(&["d/z"])).is_some());
        assert!(fences.covered_by_another("d/z/a", owner));
        assert!(!fences.covers(ROOT_KEY));
        assert!(Fences::default().try_raise(&keys(&[ROOT_KEY])).is_none());
    }

    /// Each raise that succeeds answers an owner of its own. A fence covers
    /// its paths for anyone, and is another owner's to every owner but its
    /// own. A refused raise answers None and raises nothing, an empty one
    /// raises nothing and answers an owner, and a lowered fence covers
    /// nothing. No owner is given twice.
    #[test]
    fn each_raise_answers_an_owner_of_its_own_and_its_fences_are_told_apart() {
        let fences = Fences::default();
        let notes = fences.try_raise(&keys(&["notes"])).expect("a free prefix");
        let drafts = fences
            .try_raise(&keys(&["drafts"]))
            .expect("a disjoint prefix");
        let empty = fences.try_raise(&[]).expect("an empty raise");
        assert_eq!(
            (notes != drafts, empty != notes && empty != drafts),
            (true, true),
            "(the two raises' owners differ, the empty raise's differs from both)"
        );
        assert_eq!(
            (
                fences.covers("notes/a.md"),
                fences.covers("drafts/b.md"),
                fences.covered_by_another("notes/a.md", notes),
                fences.covered_by_another("notes/a.md", drafts),
                fences.covered_by_another("drafts/b.md", drafts),
                fences.covered_by_another("drafts/b.md", notes),
                fences.covered_by_another("other.md", empty),
            ),
            (true, true, false, true, false, true, false),
            "(notes/a.md covered, drafts/b.md covered, notes/a.md another's to its owner, to \
             drafts' owner, drafts/b.md another's to its owner, to notes' owner, a path under \
             no fence another's)"
        );
        let refused = fences.try_raise(&keys(&["free", "notes/a"]));
        assert_eq!(
            (refused, fences.covers("free")),
            (None, false),
            "(a raise beside one under a raised fence, its free prefix raised)"
        );
        fences.lower(&keys(&["notes"]));
        assert_eq!(
            (
                fences.covers("notes/a.md"),
                fences.covered_by_another("notes/a.md", drafts),
                fences.covers("drafts/b.md"),
            ),
            (false, false, true),
            "(the lowered fence's path covered, another's to drafts' owner, the other fence's \
             path covered)"
        );
        let again = fences
            .try_raise(&keys(&["notes"]))
            .expect("a lowered prefix is free");
        assert!(
            ![notes, drafts, empty].contains(&again),
            "an owner is never given twice"
        );
    }

    /// A mutation turned into its fenced state lets its share of the lease
    /// go and keeps its claim: the tree is free, no key is in use and its
    /// prefix is still fenced, until the value drops and no fence is left.
    /// A share of the lease kept past the turn keeps the keys and the tree
    /// until it drops.
    #[tokio::test(start_paused = true)]
    async fn a_turned_mutation_holds_its_fences_alone_until_it_drops() {
        let gate = PathGate::enabled();
        let fenced = turned(&gate, PLANNED).await;
        assert_eq!(
            (
                gate.test_tree_free(),
                gate.test_keys_in_use(),
                gate.fences().covers("notes"),
                gate.fences().covers("notes/new.md"),
            ),
            (true, 0, true, true),
            "(the tree free, the keys in use, the prefix fenced, a path under it fenced) once \
             turned"
        );
        drop(fenced);
        assert!(holds_nothing(&gate), "the value lets its fence go");

        let (calls, claims) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let admitted = top_level(gate.admit_mutation(
            Op::Move,
            gate.test_generation(),
            None,
            inventory(&[Ok(PLANNED)], &calls),
            claim(&gate, &claims),
        ))
        .await
        .expect("admitted");
        let share = admitted.lease.share();
        let fenced = admitted.into_fenced();
        let kept = (
            gate.test_tree_free(),
            gate.test_users("notes"),
            gate.test_users("notes/a.md"),
            gate.fences().covers("notes/a.md"),
        );
        drop(share);
        let let_go = (
            gate.test_tree_free(),
            gate.test_keys_in_use(),
            gate.fences().covers("notes/a.md"),
        );
        drop(fenced);
        assert_eq!(
            (kept, let_go, holds_nothing(&gate)),
            ((false, 1, 1, true), (true, 0, true), true),
            "((the tree free, each key's users, the prefix fenced) while a share is kept, (the \
             tree free, the keys in use, the prefix fenced) once it drops, nothing held once the \
             value drops)"
        );
    }

    /// A turned mutation's owner re-enters at once, in one attempt: its
    /// lease holds exactly the sealed keys, taken in order, one user each,
    /// and the tree shared, which no writer takes while it lives and an
    /// unrelated key's admission shares at once. Dropped, the lease leaves
    /// the tree free, no key in use and the fence raised, and the owner
    /// re-enters again.
    #[tokio::test(start_paused = true)]
    async fn a_turned_mutation_reenters_its_sealed_keys_at_once() {
        let gate = PathGate::enabled();
        let (calls, claims) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let fenced = top_level(gate.admit_mutation(
            Op::Move,
            gate.test_generation(),
            None,
            inventory(&[Ok(ADDED)], &calls),
            claim(&gate, &claims),
        ))
        .await
        .expect("admitted")
        .into_fenced();
        let (start, before) = (Instant::now(), gate.test_attempts());
        let lease = top_level(fenced.reenter(Op::Move, None))
            .await
            .expect("its own fences pass");
        let reentered = (
            start.elapsed(),
            gate.test_attempts() - before,
            (lease.op(), lease.generation()),
            ADDED
                .iter()
                .map(|key| gate.test_users(key))
                .collect::<Vec<_>>(),
            gate.test_keys_in_use(),
            gate.test_tree_free(),
        );
        let asked = Instant::now();
        let beside =
            top_level(gate.admit(Op::Read, gate.test_generation(), keys(&["other.md"]), None))
                .await
                .map(drop);
        assert_eq!(
            (reentered, lease.keys(), (beside, asked.elapsed())),
            (
                (
                    Duration::ZERO,
                    1,
                    (Op::Move, 0),
                    vec![1; ADDED.len()],
                    ADDED.len(),
                    false
                ),
                ADDED.to_vec(),
                (Ok(()), Duration::ZERO)
            ),
            "((the time, the attempts, (the op, the generation), each sealed key's users, the \
             keys in use, the tree free) of the re-entry, the keys in the order taken, (an \
             unrelated key beside it, the time))"
        );
        drop(lease);
        let dropped = (holds_no_lease(&gate), gate.fences().covers("notes/c.md"));
        let again = top_level(fenced.reenter(Op::Move, None)).await.map(drop);
        drop(fenced);
        assert_eq!(
            (dropped, again, holds_nothing(&gate)),
            ((true, true), Ok(()), true),
            "((no lease held, the prefix fenced) once the lease drops, a second re-entry, \
             nothing held once the value drops)"
        );
    }

    /// While a mutation is turned its fences refuse every other entrant: an
    /// admission under its prefix answers busy at the admission's deadline
    /// after a paced number of attempts, a try answers None, and a second
    /// mutation of keys under the prefix answers busy, refused at its look at
    /// the fences over its keys and so never asking its claim, none of them
    /// holding anything after it, and the fence stays raised.
    #[tokio::test(start_paused = true)]
    async fn a_turned_mutations_fences_refuse_every_other_entrant() {
        let gate = PathGate::enabled();
        let fenced = turned(&gate, PLANNED).await;

        let (start, before) = (Instant::now(), gate.test_attempts());
        let admitted = top_level(gate.admit(
            Op::Write,
            gate.test_generation(),
            keys(&["notes/a.md"]),
            None,
        ))
        .await
        .map(drop);
        let made = gate.test_attempts() - before;
        let admit = (admitted, start.elapsed(), holds_no_lease(&gate));

        let tried =
            top_level(async { gate.try_admit(Op::Flush, gate.test_generation(), "notes/a.md") })
                .await
                .map(drop);
        let tried = (tried, holds_no_lease(&gate));

        let (calls, claims) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let start = Instant::now();
        let second = top_level(gate.admit_mutation(
            Op::Delete,
            gate.test_generation(),
            None,
            inventory(&[Ok(CHANGED)], &calls),
            claim(&gate, &claims),
        ))
        .await;
        let second = (
            matches!(second, Err(Refused::Busy)),
            start.elapsed(),
            claims.load(Ordering::SeqCst),
            holds_no_lease(&gate),
        );

        assert_eq!(
            (admit, tried, second, gate.fences().covers("notes/a.md")),
            (
                (Err(Busy), ADMISSION_WAIT, true),
                (None, true),
                (true, ADMISSION_WAIT, 0, true),
                true
            ),
            "((the answer, the time, nothing held) of an admission under the prefix, (the \
             answer, nothing held) of a try, (busy, the time, its claims asked, nothing held) \
             of a second mutation, the prefix still fenced)"
        );
        assert!((2..=101).contains(&made), "{made} attempts in a second");
        drop(fenced);
        assert!(holds_nothing(&gate));
    }

    /// A fence of another owner over one of a turned mutation's sealed keys,
    /// here a path it holds by its exact key outside its prefix, refuses the
    /// owner's re-entry at each attempt, paced until its deadline: busy,
    /// holding nothing, its own fence still raised. With that fence lowered
    /// the owner re-enters at once.
    #[tokio::test(start_paused = true)]
    async fn a_reentry_meets_another_owners_fence_over_a_sealed_key_until_its_deadline() {
        let gate = PathGate::enabled();
        let fenced = turned(&gate, WITH_EXACT).await;
        let elsewhere = keys(&["elsewhere.md"]);
        gate.fences()
            .try_raise(&elsewhere)
            .expect("fixture: another owner's fence");
        let (start, before) = (Instant::now(), gate.test_attempts());
        let answer = top_level(fenced.reenter(Op::Move, None)).await.map(drop);
        let made = gate.test_attempts() - before;
        assert_eq!(
            (
                answer,
                start.elapsed(),
                holds_no_lease(&gate),
                gate.fences().covers("notes/a.md"),
            ),
            (Err(Busy), ADMISSION_WAIT, true, true),
            "(the answer, the time, nothing held, its own fence raised)"
        );
        assert!((2..=101).contains(&made), "{made} attempts in a second");

        gate.fences().lower(&elsewhere);
        let start = Instant::now();
        let lease = top_level(fenced.reenter(Op::Move, None))
            .await
            .expect("admitted once the other fence is lowered");
        assert_eq!(
            (start.elapsed(), lease.keys()),
            (Duration::ZERO, WITH_EXACT.to_vec()),
            "(the time, the keys held)"
        );
    }

    /// A re-entry is one admission with one deadline: a sealed key held past
    /// it answers busy at the admission's wait, nothing held; an earlier
    /// cutoff ends it at the cutoff; a cutoff not in the future answers busy
    /// before any attempt; and a tree held by another answers busy at the
    /// deadline with no key taken. The fence stays raised throughout.
    #[tokio::test(start_paused = true)]
    async fn a_reentry_is_bounded_by_its_deadline_or_its_callers_cutoff() {
        let gate = PathGate::enabled();
        let fenced = turned(&gate, PLANNED).await;

        let held = gate.test_hold_key("notes/a.md").await;
        let (start, before) = (Instant::now(), gate.test_attempts());
        let answer = tokio::time::timeout(
            ADMISSION_WAIT * 5,
            top_level(fenced.reenter(Op::Move, None)),
        )
        .await
        .expect("the re-entry ends at its own deadline")
        .map(drop);
        let past_the_deadline = (
            answer,
            start.elapsed(),
            gate.test_attempts() - before,
            gate.test_users("notes"),
            gate.test_tree_free(),
        );
        let start = Instant::now();
        let cutoff = start + Duration::from_millis(250);
        let answer = top_level(fenced.reenter(Op::Move, Some(cutoff)))
            .await
            .map(drop);
        let at_the_cutoff = (answer, start.elapsed());
        drop(held);

        let (start, before) = (Instant::now(), gate.test_attempts());
        let mut answers = Vec::new();
        for cutoff in [start, start - RETRY_PACE] {
            answers.push(
                top_level(fenced.reenter(Op::Move, Some(cutoff)))
                    .await
                    .map(drop),
            );
        }
        let passed = (
            answers,
            gate.test_attempts() - before,
            start.elapsed(),
            holds_no_lease(&gate),
        );

        let tree = gate.test_hold_tree().await;
        let start = Instant::now();
        let answer = top_level(fenced.reenter(Op::Move, None)).await.map(drop);
        let tree_held = (answer, start.elapsed(), gate.test_keys_in_use());
        drop(tree);

        assert_eq!(
            (
                past_the_deadline,
                at_the_cutoff,
                passed,
                tree_held,
                holds_no_lease(&gate),
                gate.fences().covers("notes/a.md"),
            ),
            (
                (Err(Busy), ADMISSION_WAIT, 1, 0, true),
                (Err(Busy), Duration::from_millis(250)),
                (vec![Err(Busy), Err(Busy)], 0, Duration::ZERO, true),
                (Err(Busy), ADMISSION_WAIT, 0),
                true,
                true,
            ),
            "((the answer, the time, the attempts, the users of the key taken first, the tree \
             free) with a sealed key held, (the answer, the time) at an earlier cutoff, (the \
             answers, the attempts, the time, nothing held) at cutoffs not in the future, (the \
             answer, the time, the keys in use) with the tree held, nothing held after, the \
             fence raised)"
        );
    }

    /// A re-entry is made in its fenced value's generation alone. Begun in a
    /// new one, or with the gate closed to its operation, it answers busy at
    /// once, before any attempt and holding nothing, and the fence stays
    /// raised until the value drops. One whose generation changes while it
    /// waits for the tree is refused as soon as it holds the tree, before it
    /// waits for a sealed key another holds.
    #[tokio::test(start_paused = true)]
    async fn a_reentry_outside_its_values_generation_is_busy_at_once() {
        let mut at_its_start = Vec::new();
        for change in ["a new generation", "the gate closed"] {
            let gate = PathGate::enabled();
            let fenced = turned(&gate, PLANNED).await;
            if change == "a new generation" {
                gate.test_advance_generation();
            } else {
                gate.test_close();
            }
            let (start, before) = (Instant::now(), gate.test_attempts());
            let answer = top_level(fenced.reenter(Op::Move, None)).await.map(drop);
            let refused = (
                answer,
                start.elapsed(),
                gate.test_attempts() - before,
                holds_no_lease(&gate),
                gate.fences().covers("notes/a.md"),
            );
            drop(fenced);
            at_its_start.push((change, refused, gate.fences().is_empty()));
        }

        let gate = PathGate::enabled();
        let fenced = Arc::new(turned(&gate, PLANNED).await);
        let tree = gate.test_hold_tree().await;
        let key = gate.test_hold_key("notes/a.md").await;
        let before = gate.test_attempts();
        let reentering = tokio::spawn(top_level({
            let fenced = Arc::clone(&fenced);
            async move { fenced.reenter(Op::Move, None).await.map(drop) }
        }));
        for _ in 0..10_000 {
            if gate.test_attempts() > before {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            gate.test_attempts() > before,
            "fixture: the re-entry waits for the tree"
        );
        gate.test_advance_generation();
        let start = Instant::now();
        drop(tree);
        let answer = reentering.await.unwrap();
        let waited = (
            answer,
            start.elapsed(),
            gate.test_users("notes"),
            gate.test_tree_free(),
        );
        drop(key);

        let refused = (Err(Busy), Duration::ZERO, 0, true, true);
        assert_eq!(
            (at_its_start, waited),
            (
                vec![
                    ("a new generation", refused, true),
                    ("the gate closed", refused, true)
                ],
                (Err(Busy), Duration::ZERO, 0, true)
            ),
            "([(the change, (the answer, the time, the attempts, no lease held, the fence \
             raised), no fence once the value drops)], (the answer, the time from the tree's \
             release, the users of the key before the held one, the tree free) of one whose \
             generation changed while it waited for the tree)"
        );
    }

    /// The root fence is not had beside a raised fence: beside a turned
    /// mutation, which holds no tree, it lets the tree go at each try and
    /// answers busy at its deadline after a paced number of attempts, the
    /// tree free after it, while a shared admission is admitted at once
    /// meanwhile. Once the value drops the root fence is had at once.
    #[tokio::test(start_paused = true)]
    async fn the_root_fence_is_not_had_beside_a_raised_fence() {
        let gate = PathGate::enabled();
        let fenced = turned(&gate, PLANNED).await;
        let (start, before) = (Instant::now(), gate.test_attempts());
        let fencing = tokio::spawn(top_level({
            let gate = Arc::clone(&gate);
            async move { gate.fence(None, None).await.map(drop) }
        }));
        tokio::time::sleep(RETRY_PACE * 3 + RETRY_PACE / 2).await;
        let asked = Instant::now();
        let beside =
            top_level(gate.admit(Op::Read, gate.test_generation(), keys(&["other.md"]), None))
                .await
                .map(drop);
        let beside = (beside, asked.elapsed());
        let answer = fencing.await.unwrap();
        let made = gate.test_attempts() - before - 1;
        assert_eq!(
            (
                answer,
                start.elapsed(),
                beside,
                gate.test_tree_free(),
                gate.fences().covers("notes/a.md"),
            ),
            (
                Err(FenceRefused::Busy),
                ADMISSION_WAIT,
                (Ok(()), Duration::ZERO),
                true,
                true
            ),
            "(the root fence's answer, its time, (a shared admission meanwhile, its time), the \
             tree free, the prefix fenced)"
        );
        assert!((2..=101).contains(&made), "{made} attempts in a second");

        drop(fenced);
        let start = Instant::now();
        let root = top_level(gate.fence(None, None)).await.map(drop);
        assert_eq!(
            (root, start.elapsed()),
            (Ok(()), Duration::ZERO),
            "(the root fence, its time) once the value drops"
        );
    }

    /// A re-entry counts in its operation as every admission that waits. An
    /// operation that holds only its fenced value is admitted to an
    /// unrelated key and re-enters; a second re-entry while the first one's
    /// lease is held fails as a nested admission; once that lease drops on
    /// a thread of its own the operation re-enters again. A re-entry with
    /// no operation scope fails as an admission with none.
    #[tokio::test(start_paused = true)]
    async fn a_reentry_counts_in_its_operation_as_every_admission_that_waits() {
        let gate = PathGate::enabled();
        let fenced = top_level(async {
            let (calls, claims) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let fenced = Arc::new(
                gate.admit_mutation(
                    Op::Move,
                    gate.test_generation(),
                    None,
                    inventory(&[Ok(PLANNED)], &calls),
                    claim(&gate, &claims),
                )
                .await
                .expect("admitted")
                .into_fenced(),
            );
            let other = gate
                .admit(Op::Read, gate.test_generation(), keys(&["other.md"]), None)
                .await;
            assert!(
                other.is_ok(),
                "an operation that holds only its fenced value is admitted elsewhere"
            );
            drop(other);
            let first = fenced
                .reenter(Op::Move, None)
                .await
                .expect("an operation that holds only its fenced value re-enters");
            let second = tokio::spawn(carry({
                let fenced = Arc::clone(&fenced);
                async move { fenced.reenter(Op::Move, None).await.map(drop) }
            }));
            let failed = second
                .await
                .expect_err("a second re-entry beside the first one's lease fails");
            assert!(
                panic_text(failed).contains("admission in an operation that holds a lease"),
                "fails as a nested admission"
            );
            std::thread::spawn(move || drop(first)).join().unwrap();
            let again = fenced.reenter(Op::Move, None).await;
            assert!(
                again.is_ok(),
                "re-enters once the first one's lease has dropped"
            );
            drop(again);
            fenced
        })
        .await;

        let unscoped = tokio::spawn({
            let fenced = Arc::clone(&fenced);
            async move { fenced.reenter(Op::Move, None).await.map(drop) }
        });
        let failed = unscoped
            .await
            .expect_err("a re-entry with no operation scope fails");
        assert!(
            panic_text(failed).contains("ran with no operation scope"),
            "fails as an admission with none does"
        );
    }

    /// A fenced value dropped on a thread of its own lowers its fences
    /// there: nothing is left held, and its prefix is admitted again.
    #[tokio::test(start_paused = true)]
    async fn a_fenced_value_dropped_on_another_thread_lowers_its_fences() {
        let gate = PathGate::enabled();
        let fenced = turned(&gate, PLANNED).await;
        std::thread::spawn(move || drop(fenced)).join().unwrap();
        assert!(holds_nothing(&gate), "its fence goes with it");
        assert!(top_level(gate.admit(
            Op::Write,
            gate.test_generation(),
            keys(&["notes/a.md"]),
            None
        ))
        .await
        .is_ok());
    }

    /// A mutation asked for as lifecycle work is refused at once, in a gate
    /// never opened and in an open one: busy before any attempt, its
    /// inventory and its claim never asked, no fence raised and nothing
    /// held.
    #[tokio::test(start_paused = true)]
    async fn a_mutation_asked_for_as_lifecycle_work_is_refused_at_once() {
        let mut seen = Vec::new();
        let mut expected = Vec::new();
        for open in [false, true] {
            for op in [Op::Close, Op::Recover] {
                let gate = if open {
                    PathGate::enabled()
                } else {
                    PathGate::new()
                };
                let (calls, claims) = (AtomicUsize::new(0), AtomicUsize::new(0));
                let (start, before) = (Instant::now(), gate.test_attempts());
                let answer = top_level(gate.admit_mutation(
                    op,
                    gate.test_generation(),
                    None,
                    inventory(&[Ok(PLANNED)], &calls),
                    claim(&gate, &claims),
                ))
                .await;
                seen.push((
                    open,
                    op,
                    matches!(answer, Err(Refused::Busy)),
                    start.elapsed(),
                    gate.test_attempts() - before,
                    calls.load(Ordering::SeqCst),
                    claims.load(Ordering::SeqCst),
                    holds_nothing(&gate),
                ));
                expected.push((open, op, true, Duration::ZERO, 0, 0, 0, true));
            }
        }
        assert_eq!(
            seen, expected,
            "(the gate open, the operation, busy, the time, the attempts, the inventories \
             taken, the claims asked, nothing held)"
        );
    }

    /// A turn keeps the generation its lease was admitted in: a mutation
    /// admitted once a root fence closed and opened the gate into a new
    /// generation re-enters at once, in that generation.
    #[tokio::test(start_paused = true)]
    async fn a_turned_mutation_reenters_in_the_generation_it_was_admitted_in() {
        let gate = PathGate::enabled();
        let root = top_level(gate.fence(None, None))
            .await
            .expect("a free tree");
        root.close();
        root.open();
        drop(root);
        let fenced = turned(&gate, PLANNED).await;
        let start = Instant::now();
        let reentered = top_level(fenced.reenter(Op::Move, None))
            .await
            .map(|lease| lease.generation());
        assert_eq!(
            (gate.test_generation(), reentered, start.elapsed()),
            (1, Ok(1), Duration::ZERO),
            "(the gate's generation, the re-entered lease's generation, the time)"
        );
    }

    /// An admission of several keys is refused by a fence over any one of
    /// them: beside a free key, a fenced one answers busy at the admission's
    /// deadline after a paced number of attempts, holding nothing after it.
    #[tokio::test(start_paused = true)]
    async fn a_fence_over_one_of_several_keys_refuses_the_admission() {
        let gate = PathGate::enabled();
        let notes = keys(&["notes"]);
        gate.fences()
            .try_raise(&notes)
            .expect("fixture: a raised fence");
        let (start, before) = (Instant::now(), gate.test_attempts());
        let answer = top_level(gate.admit(
            Op::Move,
            gate.test_generation(),
            keys(&["free.md", "notes/a.md"]),
            None,
        ))
        .await
        .map(drop);
        let made = gate.test_attempts() - before;
        assert_eq!(
            (answer, start.elapsed(), holds_no_lease(&gate)),
            (Err(Busy), ADMISSION_WAIT, true),
            "(the answer, the time, nothing held)"
        );
        assert!((2..=101).contains(&made), "{made} attempts in a second");
        gate.fences().lower(&notes);
        assert!(top_level(gate.admit(
            Op::Move,
            gate.test_generation(),
            keys(&["free.md", "notes/a.md"]),
            None
        ))
        .await
        .is_ok());
    }

    /// A root fence that waits beside a raised fence is had by the same call
    /// at its next try once the fence is lowered, not at its deadline.
    #[tokio::test(start_paused = true)]
    async fn a_root_fence_is_had_at_its_next_try_once_the_fence_beside_it_is_lowered() {
        let gate = PathGate::enabled();
        let fenced = turned(&gate, PLANNED).await;
        let start = Instant::now();
        let fencing = tokio::spawn(top_level({
            let gate = Arc::clone(&gate);
            async move { gate.fence(None, None).await.map(drop) }
        }));
        tokio::time::sleep(RETRY_PACE * 3 + RETRY_PACE / 2).await;
        drop(fenced);
        let answer = fencing.await.unwrap();
        assert_eq!(
            (answer, start.elapsed()),
            (Ok(()), RETRY_PACE * 4),
            "(the root fence's answer, its time)"
        );
    }

    /// A fake claim over no prefix: an owner, and no fence.
    struct Unclaimed(FenceOwner);

    impl OwnedFences for Unclaimed {
        fn owner(&self) -> FenceOwner {
            self.0
        }
    }

    /// The inventory of a mutation of no prefix and no key.
    const NOTHING: &[&str] = &[];

    /// A mutation of no prefix and no key, turned, raises no fence. Its
    /// re-entry holds the tree and no key until its lease drops, a root
    /// fence is had beside it at once, and once that root fence closed and
    /// opened the gate into a new generation, the value's re-entry answers
    /// busy at once, before any attempt, while a new mutation is admitted.
    #[tokio::test(start_paused = true)]
    async fn a_turned_mutation_of_no_prefix_holds_back_nothing() {
        let gate = PathGate::enabled();
        let calls = AtomicUsize::new(0);
        let fenced = top_level(gate.admit_mutation(
            Op::Move,
            gate.test_generation(),
            None,
            inventory(&[Ok(NOTHING)], &calls),
            |_: &[String]| Ok(gate.fences().try_raise(&[]).map(Unclaimed)),
        ))
        .await
        .expect("admitted")
        .into_fenced();
        let turned = (
            gate.test_tree_free(),
            gate.test_keys_in_use(),
            gate.fences().is_empty(),
        );

        let start = Instant::now();
        let lease = top_level(fenced.reenter(Op::Move, None))
            .await
            .expect("re-entered");
        let reentered = (start.elapsed(), lease.keys().len(), gate.test_tree_free());
        drop(lease);
        let let_go = gate.test_tree_free();

        let start = Instant::now();
        let root = top_level(gate.fence(None, None))
            .await
            .expect("a root fence beside the value");
        let had = start.elapsed();
        root.close();
        root.open();
        drop(root);

        let (start, before) = (Instant::now(), gate.test_attempts());
        let answer = top_level(fenced.reenter(Op::Move, None)).await.map(drop);
        let left_behind = (answer, start.elapsed(), gate.test_attempts() - before);
        let claims = AtomicUsize::new(0);
        let admitted = top_level(gate.admit_mutation(
            Op::Move,
            gate.test_generation(),
            None,
            inventory(&[Ok(PLANNED)], &calls),
            claim(&gate, &claims),
        ))
        .await
        .is_ok();

        assert_eq!(
            (turned, reentered, let_go, had, left_behind, admitted),
            (
                (true, 0, true),
                (Duration::ZERO, 0, false),
                true,
                Duration::ZERO,
                (Err(Busy), Duration::ZERO, 0),
                true
            ),
            "((the tree free, the keys in use, no fence) once turned, (the time, the keys held, \
             the tree free) of the re-entry, the tree free once its lease drops, the time to a \
             root fence beside the value, (the answer, the time, the attempts) of a re-entry in \
             a new generation, a new mutation admitted)"
        );
    }

    /// A mutation of no prefix and no key, admitted at `gate` in an
    /// operation of its own and turned: its fenced value raises no fence.
    async fn turned_of_nothing(gate: &Arc<PathGate>) -> Fenced<Unclaimed> {
        let calls = AtomicUsize::new(0);
        top_level(gate.admit_mutation(
            Op::Move,
            gate.test_generation(),
            None,
            inventory(&[Ok(NOTHING)], &calls),
            |_: &[String]| Ok(gate.fences().try_raise(&[]).map(Unclaimed)),
        ))
        .await
        .expect("fixture: the mutation is admitted")
        .into_fenced()
    }

    /// The exclusive re-entry of `fenced`, on a task of its own in an
    /// operation of its own; its lease is let go as soon as it answers.
    fn spawn_exclusive(fenced: &Arc<Fenced<Claimed>>) -> tokio::task::JoinHandle<Result<(), Busy>> {
        let fenced = Arc::clone(fenced);
        tokio::spawn(top_level(async move {
            fenced.reenter_exclusive(Op::Move, None).await.map(drop)
        }))
    }

    /// An admission of `path`, on a task of its own in an operation of its
    /// own: its answer, its lease let go at once, and the time it took.
    fn spawn_admit(
        gate: &Arc<PathGate>,
        path: &'static str,
    ) -> tokio::task::JoinHandle<(Result<(), Busy>, Duration)> {
        let gate = Arc::clone(gate);
        tokio::spawn(top_level(async move {
            let asked = Instant::now();
            let answer = gate
                .admit(Op::Read, gate.test_generation(), keys(&[path]), None)
                .await
                .map(drop);
            (answer, asked.elapsed())
        }))
    }

    /// A turned mutation's owner re-enters with the tree exclusive at once,
    /// in one attempt: its lease holds the tree and exactly the sealed keys,
    /// taken in order, one user each, and the fence stays raised. Dropped
    /// with no downgrade it leaves the tree free, no key in use and the
    /// fence raised, and the owner re-enters shared and then exclusive
    /// again.
    #[tokio::test(start_paused = true)]
    async fn an_exclusive_reentry_holds_the_tree_and_its_sealed_keys_at_once() {
        let gate = PathGate::enabled();
        let fenced = turned(&gate, ADDED).await;
        let sealed = fenced.sealed_keys().to_vec();
        let (start, before) = (Instant::now(), gate.test_attempts());
        let lease = top_level(fenced.reenter_exclusive(Op::Move, None))
            .await
            .expect("its own fences pass");
        let reentered = (
            start.elapsed(),
            gate.test_attempts() - before,
            (lease.op(), lease.generation()),
            keys(&lease.keys()),
            ADDED
                .iter()
                .map(|key| gate.test_users(key))
                .collect::<Vec<_>>(),
            gate.test_keys_in_use(),
            gate.test_tree_free(),
        );
        let held = (
            ADDED.iter().all(|key| lease.holds(key)),
            lease.holds("other.md"),
            gate.fences().covers("notes/c.md"),
        );
        drop(lease);
        let dropped = (holds_no_lease(&gate), gate.fences().covers("notes/c.md"));
        let shared = top_level(fenced.reenter(Op::Move, None)).await.map(drop);
        let exclusive = top_level(fenced.reenter_exclusive(Op::Move, None))
            .await
            .map(drop);
        drop(fenced);
        assert_eq!(
            (
                sealed,
                reentered,
                held,
                dropped,
                shared,
                exclusive,
                holds_nothing(&gate)
            ),
            (
                keys(ADDED),
                (
                    Duration::ZERO,
                    1,
                    (Op::Move, 0),
                    keys(ADDED),
                    vec![1; ADDED.len()],
                    ADDED.len(),
                    false
                ),
                (true, false, true),
                (true, true),
                Ok(()),
                Ok(()),
                true
            ),
            "(the sealed keys, (the time, the attempts, (the op, the generation), the keys in \
             the order taken, each sealed key's users, the keys in use, the tree free) of the \
             re-entry, (each sealed key held, other.md held, the prefix fenced), (no lease \
             held, the prefix fenced) once it drops, a shared re-entry, an exclusive one again, \
             nothing held once the value drops)"
        );
    }

    /// While an exclusive lease lives no other lease of its gate is had: an
    /// admission elsewhere answers busy at its deadline in one attempt,
    /// taking no key; a try answers None; and another fenced value's
    /// re-entry answers busy at its deadline, shared, and exclusive after a
    /// paced number of attempts. Once it drops the admission is had at
    /// once. With no fence raised, a root fence beside an exclusive lease
    /// that holds no key answers busy at its deadline after a paced number
    /// of attempts, and is had at once once the lease drops.
    #[tokio::test(start_paused = true)]
    async fn an_exclusive_lease_holds_back_every_other_lease() {
        let gate = PathGate::enabled();
        let fenced = turned(&gate, PLANNED).await;
        let nothing = turned_of_nothing(&gate).await;
        let lease = top_level(fenced.reenter_exclusive(Op::Move, None))
            .await
            .expect("admitted");

        let (start, before) = (Instant::now(), gate.test_attempts());
        let admitted =
            top_level(gate.admit(Op::Read, gate.test_generation(), keys(&["other.md"]), None))
                .await
                .map(drop);
        let admit = (
            admitted,
            start.elapsed(),
            gate.test_attempts() - before,
            gate.test_keys_in_use(),
            (gate.test_users("notes"), gate.test_users("notes/a.md")),
        );
        let tried =
            top_level(async { gate.try_admit(Op::Flush, gate.test_generation(), "other.md") })
                .await
                .map(drop);
        let start = Instant::now();
        let shared = top_level(nothing.reenter(Op::Move, None)).await.map(drop);
        let shared = (shared, start.elapsed());
        let (start, before) = (Instant::now(), gate.test_attempts());
        let exclusive = top_level(nothing.reenter_exclusive(Op::Move, None))
            .await
            .map(drop);
        let made = gate.test_attempts() - before;
        let exclusive = (exclusive, start.elapsed());
        drop(lease);
        let asked = Instant::now();
        let again =
            top_level(gate.admit(Op::Read, gate.test_generation(), keys(&["other.md"]), None))
                .await
                .map(drop);
        let again = (again, asked.elapsed());
        assert_eq!(
            (admit, tried, shared, exclusive, again),
            (
                (Err(Busy), ADMISSION_WAIT, 1, 2, (1, 1)),
                None,
                (Err(Busy), ADMISSION_WAIT),
                (Err(Busy), ADMISSION_WAIT),
                (Ok(()), Duration::ZERO)
            ),
            "((the answer, the time, the attempts, the keys in use, (notes' users, \
             notes/a.md's users)) of an admission elsewhere, a try, (the answer, the time) of \
             another value's shared re-entry, (the answer, the time) of its exclusive one, (the \
             answer, the time) of the admission once the lease drops)"
        );
        assert!((2..=101).contains(&made), "{made} attempts in a second");
        drop((fenced, nothing));

        let gate = PathGate::enabled();
        let nothing = turned_of_nothing(&gate).await;
        let lease = top_level(nothing.reenter_exclusive(Op::Move, None))
            .await
            .expect("admitted");
        let holding = (
            gate.test_tree_free(),
            gate.test_keys_in_use(),
            gate.fences().is_empty(),
        );
        let (start, before) = (Instant::now(), gate.test_attempts());
        let root = top_level(gate.fence(None, None)).await.map(drop);
        let made = gate.test_attempts() - before;
        let root = (root, start.elapsed());
        drop(lease);
        let start = Instant::now();
        let had = top_level(gate.fence(None, None)).await.map(drop);
        let had = (had, start.elapsed());
        assert_eq!(
            (holding, root, had),
            (
                (false, 0, true),
                (Err(FenceRefused::Busy), ADMISSION_WAIT),
                (Ok(()), Duration::ZERO)
            ),
            "((the tree free, the keys in use, no fence) under the lease, (the answer, the time) \
             of a root fence beside it, (the answer, the time) of one once it drops)"
        );
        assert!((2..=101).contains(&made), "{made} attempts in a second");
    }

    /// An exclusive re-entry beside a shared lease tries on the pace and
    /// never queues a writer: a shared admission made while it tries is
    /// admitted at once, and it answers busy at its deadline after a paced
    /// number of attempts, holding nothing, the fence raised. A caller's
    /// earlier cutoff ends it at the cutoff, and a cutoff not in the future
    /// answers busy before any attempt, though nothing contends. Once the
    /// shared lease drops while it tries, the same call is admitted at its
    /// next try.
    #[tokio::test(start_paused = true)]
    async fn an_exclusive_reentry_beside_a_shared_lease_tries_on_the_pace_and_never_queues() {
        let gate = PathGate::enabled();
        let fenced = Arc::new(turned(&gate, PLANNED).await);
        let shared =
            top_level(gate.admit(Op::Read, gate.test_generation(), keys(&["other.md"]), None))
                .await
                .expect("admitted");

        let (start, before) = (Instant::now(), gate.test_attempts());
        let reentering = spawn_exclusive(&fenced);
        tokio::time::sleep(RETRY_PACE * 3 + RETRY_PACE / 2).await;
        let trying = !reentering.is_finished();
        let asked = Instant::now();
        let beside =
            top_level(gate.admit(Op::Read, gate.test_generation(), keys(&["third.md"]), None))
                .await
                .map(drop);
        let beside = (beside, asked.elapsed());
        let answer = reentering.await.unwrap();
        let made = gate.test_attempts() - before - 1;
        let paced = (
            trying,
            beside,
            answer,
            start.elapsed(),
            gate.test_users("other.md"),
            gate.test_keys_in_use(),
            gate.fences().covers("notes/a.md"),
        );

        let start = Instant::now();
        let cutoff = start + Duration::from_millis(250);
        let answer = top_level(fenced.reenter_exclusive(Op::Move, Some(cutoff)))
            .await
            .map(drop);
        let at_the_cutoff = (
            answer,
            start.elapsed(),
            gate.test_users("other.md"),
            gate.test_keys_in_use(),
            gate.fences().covers("notes/a.md"),
        );
        drop(shared);

        let (start, before) = (Instant::now(), gate.test_attempts());
        let mut answers = Vec::new();
        for cutoff in [start, start - RETRY_PACE] {
            answers.push(
                top_level(fenced.reenter_exclusive(Op::Move, Some(cutoff)))
                    .await
                    .map(drop),
            );
        }
        let passed = (
            answers,
            gate.test_attempts() - before,
            start.elapsed(),
            holds_no_lease(&gate),
        );

        let shared =
            top_level(gate.admit(Op::Read, gate.test_generation(), keys(&["other.md"]), None))
                .await
                .expect("admitted");
        let start = Instant::now();
        let reentering = spawn_exclusive(&fenced);
        tokio::time::sleep(RETRY_PACE * 3 + RETRY_PACE / 2).await;
        drop(shared);
        let answer = reentering.await.unwrap();
        let next_try = (answer, start.elapsed());

        assert_eq!(
            (paced, at_the_cutoff, passed, next_try),
            (
                (
                    true,
                    (Ok(()), Duration::ZERO),
                    Err(Busy),
                    ADMISSION_WAIT,
                    1,
                    1,
                    true
                ),
                (Err(Busy), Duration::from_millis(250), 1, 1, true),
                (vec![Err(Busy), Err(Busy)], 0, Duration::ZERO, true),
                (Ok(()), RETRY_PACE * 4)
            ),
            "((still trying a few ticks in, (a shared admission then, its time), the answer, the \
             time, other.md's users, the keys in use, the prefix fenced) beside a shared lease, \
             (the answer, the time, other.md's users, the keys in use, the prefix fenced) at an \
             earlier cutoff, (the answers, the attempts, the time, nothing held) at cutoffs not \
             in the future, (the answer, the time) once the shared lease drops while it tries)"
        );
        assert!((2..=101).contains(&made), "{made} attempts in a second");
    }

    /// An exclusive re-entry tries each sealed key and never waits for one:
    /// beside a sealed key held without it, each try that has the tree lets
    /// the key it took before and then the tree go, so between its tries
    /// the tree is free and an unrelated admission is had at once. It
    /// answers busy at its deadline after a paced number of attempts,
    /// holding nothing of its own, the fence raised, and once the key is let
    /// go it is admitted at once.
    #[tokio::test(start_paused = true)]
    async fn an_exclusive_reentry_tries_a_held_sealed_key_and_never_waits_for_it() {
        let gate = PathGate::enabled();
        let fenced = Arc::new(turned(&gate, PLANNED).await);
        let held = gate.test_hold_key("notes/a.md").await;
        let (start, before) = (Instant::now(), gate.test_attempts());
        let reentering = spawn_exclusive(&fenced);
        tokio::time::sleep(RETRY_PACE * 3 + RETRY_PACE / 2).await;
        assert_eq!(
            (
                !reentering.is_finished(),
                gate.test_tree_free(),
                gate.test_users("notes"),
                gate.test_users("notes/a.md"),
            ),
            (true, true, 0, 1),
            "(still trying, the tree free, notes' users, notes/a.md's users) a few ticks in"
        );
        let asked = Instant::now();
        let beside =
            top_level(gate.admit(Op::Read, gate.test_generation(), keys(&["other.md"]), None))
                .await
                .map(drop);
        let beside = (beside, asked.elapsed());
        let answer = reentering.await.unwrap();
        let made = gate.test_attempts() - before - 1;
        let refused = (
            answer,
            start.elapsed(),
            gate.test_tree_free(),
            gate.test_users("notes"),
            gate.test_users("notes/a.md"),
            gate.fences().covers("notes/a.md"),
        );
        drop(held);
        let (start, before) = (Instant::now(), gate.test_attempts());
        let admitted = top_level(fenced.reenter_exclusive(Op::Move, None))
            .await
            .map(drop);
        let admitted = (admitted, start.elapsed(), gate.test_attempts() - before);
        assert_eq!(
            (beside, refused, admitted),
            (
                (Ok(()), Duration::ZERO),
                (Err(Busy), ADMISSION_WAIT, true, 0, 1, true),
                (Ok(()), Duration::ZERO, 1)
            ),
            "((an unrelated admission while it tries, its time), (the answer, the time, the \
             tree free, notes' users, notes/a.md's users, the prefix fenced) with the key held, \
             (the answer, the time, the attempts) once it is let go)"
        );
        assert!((2..=101).contains(&made), "{made} attempts in a second");
    }

    /// A fence of another owner over one of a turned mutation's sealed keys,
    /// here a path it holds by its exact key outside its prefix, refuses the
    /// owner's exclusive re-entry at each try: the try lets the keys and
    /// then the tree go, so between its tries the tree is free, no key is in
    /// use and an unrelated admission is had at once. It answers busy at its
    /// deadline after a paced number of attempts, holding nothing, its own
    /// fence raised, and with that fence lowered it is admitted at once.
    #[tokio::test(start_paused = true)]
    async fn an_exclusive_reentry_meets_another_owners_fence_over_a_sealed_key_until_its_deadline()
    {
        let gate = PathGate::enabled();
        let fenced = Arc::new(turned(&gate, WITH_EXACT).await);
        let elsewhere = keys(&["elsewhere.md"]);
        gate.fences()
            .try_raise(&elsewhere)
            .expect("fixture: another owner's fence");
        let (start, before) = (Instant::now(), gate.test_attempts());
        let reentering = spawn_exclusive(&fenced);
        tokio::time::sleep(RETRY_PACE * 3 + RETRY_PACE / 2).await;
        assert_eq!(
            (
                !reentering.is_finished(),
                gate.test_tree_free(),
                gate.test_keys_in_use(),
            ),
            (true, true, 0),
            "(still trying, the tree free, the keys in use) a few ticks in"
        );
        let asked = Instant::now();
        let beside =
            top_level(gate.admit(Op::Read, gate.test_generation(), keys(&["other.md"]), None))
                .await
                .map(drop);
        let beside = (beside, asked.elapsed());
        let answer = reentering.await.unwrap();
        let made = gate.test_attempts() - before - 1;
        let refused = (
            answer,
            start.elapsed(),
            holds_no_lease(&gate),
            gate.fences().covers("notes/a.md"),
        );
        gate.fences().lower(&elsewhere);
        let start = Instant::now();
        let lease = top_level(fenced.reenter_exclusive(Op::Move, None))
            .await
            .expect("admitted once the other fence is lowered");
        let admitted = (start.elapsed(), keys(&lease.keys()));
        drop(lease);
        assert_eq!(
            (beside, refused, admitted),
            (
                (Ok(()), Duration::ZERO),
                (Err(Busy), ADMISSION_WAIT, true, true),
                (Duration::ZERO, keys(WITH_EXACT))
            ),
            "((an unrelated admission while it tries, its time), (the answer, the time, nothing \
             held, its own fence raised) beside the other fence, (the time, the keys held) once \
             it is lowered)"
        );
        assert!((2..=101).contains(&made), "{made} attempts in a second");
    }

    /// An exclusive re-entry is made in its fenced value's generation alone.
    /// Begun in a new one, or with the gate closed to its operation, it
    /// answers busy at once, before any attempt and holding nothing, and the
    /// fence stays raised until the value drops. One whose generation
    /// changes while it tries answers busy at its next try that has the
    /// tree, holding nothing, the fence raised. A mutation admitted once a
    /// root fence closed and opened the gate into a new generation re-enters
    /// exclusive at once, in that generation, and the lease it downgrades to
    /// keeps that generation.
    #[tokio::test(start_paused = true)]
    async fn an_exclusive_reentry_is_made_in_its_values_generation_alone() {
        let mut at_its_start = Vec::new();
        for change in ["a new generation", "the gate closed"] {
            let gate = PathGate::enabled();
            let fenced = turned(&gate, PLANNED).await;
            if change == "a new generation" {
                gate.test_advance_generation();
            } else {
                gate.test_close();
            }
            let (start, before) = (Instant::now(), gate.test_attempts());
            let answer = top_level(fenced.reenter_exclusive(Op::Move, None))
                .await
                .map(drop);
            let refused = (
                answer,
                start.elapsed(),
                gate.test_attempts() - before,
                holds_no_lease(&gate),
                gate.fences().covers("notes/a.md"),
            );
            drop(fenced);
            at_its_start.push((change, refused, gate.fences().is_empty()));
        }

        let gate = PathGate::enabled();
        let fenced = Arc::new(turned(&gate, PLANNED).await);
        let shared =
            top_level(gate.admit(Op::Read, gate.test_generation(), keys(&["other.md"]), None))
                .await
                .expect("admitted");
        let start = Instant::now();
        let reentering = spawn_exclusive(&fenced);
        tokio::time::sleep(RETRY_PACE * 3 + RETRY_PACE / 2).await;
        gate.test_advance_generation();
        drop(shared);
        let answer = reentering.await.unwrap();
        let changed = (
            answer,
            start.elapsed(),
            holds_no_lease(&gate),
            gate.fences().covers("notes/a.md"),
        );

        let gate = PathGate::enabled();
        let root = top_level(gate.fence(None, None))
            .await
            .expect("a free tree");
        root.close();
        root.open();
        drop(root);
        let fenced = turned(&gate, PLANNED).await;
        let start = Instant::now();
        let reentered = top_level(fenced.reenter_exclusive(Op::Move, None))
            .await
            .map(|lease| (lease.generation(), lease.downgrade().generation()));
        let new_generation = (gate.test_generation(), reentered, start.elapsed());

        let refused = (Err(Busy), Duration::ZERO, 0, true, true);
        assert_eq!(
            (at_its_start, changed, new_generation),
            (
                vec![
                    ("a new generation", refused, true),
                    ("the gate closed", refused, true)
                ],
                (Err(Busy), RETRY_PACE * 4, true, true),
                (1, Ok((1, 1)), Duration::ZERO)
            ),
            "([(the change, (the answer, the time, the attempts, no lease held, the fence \
             raised), no fence once the value drops)], (the answer, the time, no lease held, the \
             fence raised) of one whose generation changed while it tried, (the gate's \
             generation, (the lease's generation, the downgraded lease's), the time) of one \
             turned in a new generation)"
        );
    }

    /// A downgrade turns an exclusive lease shared with every key kept:
    /// admissions that waited for the tree have it from there, so one of a
    /// path the lease does not hold is admitted and one of a sealed key no
    /// fence covers comes to wait for that key. The shared lease holds what
    /// the exclusive one held, covers a sealed key at its gate and leaves
    /// the tree to a try elsewhere; once it and its share drop the waiting
    /// admission is admitted, and nothing is held but the fence.
    #[tokio::test(start_paused = true)]
    async fn a_downgrade_keeps_the_keys_and_opens_the_tree_to_shared_admissions() {
        let gate = PathGate::enabled();
        let fenced = turned(&gate, WITH_EXACT).await;
        let lease = top_level(fenced.reenter_exclusive(Op::Move, None))
            .await
            .expect("admitted");
        let exclusive = (keys(&lease.keys()), lease.op(), lease.generation());
        let other = spawn_admit(&gate, "other.md");
        let elsewhere = spawn_admit(&gate, "elsewhere.md");
        tokio::time::sleep(RETRY_PACE * 3 + RETRY_PACE / 2).await;
        let waiting = (
            other.is_finished(),
            elsewhere.is_finished(),
            gate.test_keys_in_use(),
            WITH_EXACT
                .iter()
                .map(|key| gate.test_users(key))
                .collect::<Vec<_>>(),
        );

        let lease = lease.downgrade();
        let other = other.await.unwrap();
        until_users(&gate, "elsewhere.md", 2).await;
        let still = elsewhere.is_finished();
        let downgraded = (keys(&lease.keys()), lease.op(), lease.generation());
        let share = lease
            .covering(&gate, "notes/a.md")
            .expect("the lease covers a sealed key at its gate");
        let tried =
            top_level(async { gate.try_admit(Op::Flush, gate.test_generation(), "free.md") })
                .await
                .map(drop);
        let shared = (lease.holds("notes/a.md"), tried);
        drop((lease, share));
        let (elsewhere, _) = elsewhere.await.unwrap();
        assert_eq!(
            (
                waiting,
                other,
                still,
                downgraded,
                shared,
                elsewhere,
                holds_no_lease(&gate),
                gate.fences().covers("notes/a.md"),
            ),
            (
                (false, false, WITH_EXACT.len(), vec![1; WITH_EXACT.len()]),
                (Ok(()), RETRY_PACE * 3 + RETRY_PACE / 2),
                false,
                exclusive,
                (true, Some(())),
                Ok(()),
                true,
                true
            ),
            "((other.md answered, elsewhere.md answered, the keys in use, each sealed key's \
             users) a few ticks in, (other.md's answer, its time) once downgraded, elsewhere.md \
             answered while it waits for its key, (the keys, the op, the generation) of the \
             shared lease, (it holds a sealed key, a try elsewhere), elsewhere.md's answer once \
             the lease drops, no lease held, the prefix fenced)"
        );
    }

    /// A downgrade turns the tree shared in one step: a writer that queued
    /// for the tree while the lease held it exclusive has not had it once
    /// the lease is downgraded, nor while the shared lease lives, and has it
    /// once that lease drops.
    #[tokio::test(start_paused = true)]
    async fn a_downgrade_never_lets_the_tree_go() {
        let gate = PathGate::enabled();
        let fenced = turned(&gate, PLANNED).await;
        let lease = top_level(fenced.reenter_exclusive(Op::Move, None))
            .await
            .expect("admitted");
        let queued = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = tokio::spawn({
            let (gate, queued) = (Arc::clone(&gate), Arc::clone(&queued));
            async move {
                // No await between the flag and the writer's first poll, in
                // which it queues behind the exclusive lease.
                queued.store(true, Ordering::SeqCst);
                drop(gate.test_hold_tree().await);
            }
        });
        for _ in 0..10_000 {
            if queued.load(Ordering::SeqCst) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(queued.load(Ordering::SeqCst), "fixture: the writer queued");
        let lease = lease.downgrade();
        let downgraded = writer.is_finished();
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        let while_it_lives = writer.is_finished();
        drop(lease);
        let had = tokio::time::timeout(ADMISSION_WAIT, writer)
            .await
            .map(|joined| joined.is_ok());
        assert_eq!(
            (downgraded, while_it_lives, had),
            (false, false, Ok(true)),
            "(the writer had the tree at the downgrade, while the shared lease lives, once it \
             drops)"
        );
    }

    /// An exclusive lease downgrades and drops on any thread: downgraded on
    /// a thread of its own it answers a shared lease of the sealed keys, one
    /// user each, beside which an unrelated admission is had at once, and
    /// that lease dropped on a thread of its own leaves nothing held but the
    /// fence, as does an exclusive lease dropped on a thread of its own with
    /// no downgrade.
    #[tokio::test(start_paused = true)]
    async fn an_exclusive_lease_downgrades_and_drops_on_any_thread() {
        let gate = PathGate::enabled();
        let fenced = turned(&gate, PLANNED).await;
        let lease = top_level(fenced.reenter_exclusive(Op::Move, None))
            .await
            .expect("admitted");
        let lease = std::thread::spawn(move || lease.downgrade())
            .join()
            .expect("the thread downgrades the lease");
        let downgraded = (
            keys(&lease.keys()),
            PLANNED
                .iter()
                .map(|key| gate.test_users(key))
                .collect::<Vec<_>>(),
            gate.test_keys_in_use(),
        );
        let asked = Instant::now();
        let beside =
            top_level(gate.admit(Op::Read, gate.test_generation(), keys(&["other.md"]), None))
                .await
                .map(drop);
        let beside = (beside, asked.elapsed());
        std::thread::spawn(move || drop(lease))
            .join()
            .expect("the thread drops the shared lease");
        let shared_dropped = (holds_no_lease(&gate), gate.fences().covers("notes/a.md"));
        let lease = top_level(fenced.reenter_exclusive(Op::Move, None))
            .await
            .expect("admitted again");
        std::thread::spawn(move || drop(lease))
            .join()
            .expect("the thread drops the exclusive lease");
        let exclusive_dropped = (holds_no_lease(&gate), gate.fences().covers("notes/a.md"));
        assert_eq!(
            (downgraded, beside, shared_dropped, exclusive_dropped),
            (
                (keys(PLANNED), vec![1; PLANNED.len()], PLANNED.len()),
                (Ok(()), Duration::ZERO),
                (true, true),
                (true, true)
            ),
            "((the keys, each sealed key's users, the keys in use) of the lease downgraded on a \
             thread, (an unrelated admission beside it, its time), (no lease held, the prefix \
             fenced) once it drops on a thread, the same once an exclusive lease drops on a \
             thread)"
        );
    }

    /// An exclusive re-entry counts in its operation as every admission that
    /// waits, through its downgrade: while the operation holds the exclusive
    /// lease, or the shared lease it was downgraded to, a carried admission
    /// fails as a nested one; once that lease drops on a thread of its own a
    /// carried admission is admitted, and so is the operation's next
    /// re-entry, exclusive and, once that lease drops on a thread of its
    /// own, shared. A carried exclusive re-entry beside the operation's
    /// shared lease fails at once, its cutoff already passed or not, and one
    /// with no operation scope fails as an admission with none. Nothing is
    /// held then but the fence, which stands until the value drops.
    #[tokio::test(start_paused = true)]
    async fn an_exclusive_reentry_counts_in_its_operation_through_its_downgrade() {
        let gate = PathGate::enabled();
        let fenced = Arc::new(turned(&gate, PLANNED).await);
        let carried = || {
            let gate = Arc::clone(&gate);
            tokio::spawn(carry(async move {
                gate.admit(Op::Read, gate.test_generation(), keys(&["other.md"]), None)
                    .await
                    .map(drop)
            }))
        };
        let nested = "admission in an operation that holds a lease";
        top_level(async {
            let lease = fenced
                .reenter_exclusive(Op::Move, None)
                .await
                .expect("admitted");
            let failed = carried()
                .await
                .expect_err("a carried admission beside the exclusive lease fails");
            assert!(
                panic_text(failed).contains(nested),
                "fails as a nested admission beside the exclusive lease"
            );

            let lease = lease.downgrade();
            let failed = carried()
                .await
                .expect_err("a carried admission beside the downgraded lease fails");
            assert!(
                panic_text(failed).contains(nested),
                "fails as a nested admission beside the downgraded lease"
            );

            std::thread::spawn(move || drop(lease))
                .join()
                .expect("the thread drops the lease");
            let admitted = carried()
                .await
                .expect("a carried admission once the downgraded lease dropped");
            assert_eq!(
                admitted,
                Ok(()),
                "admitted once the downgraded lease dropped"
            );

            let again = fenced
                .reenter_exclusive(Op::Move, None)
                .await
                .expect("re-enters exclusive once the downgraded lease dropped");
            std::thread::spawn(move || drop(again))
                .join()
                .expect("the thread drops the exclusive lease");
            let shared = fenced
                .reenter(Op::Move, None)
                .await
                .expect("re-enters shared once the exclusive lease dropped");

            let start = Instant::now();
            let reentering = tokio::spawn(carry({
                let fenced = Arc::clone(&fenced);
                async move { fenced.reenter_exclusive(Op::Move, None).await.map(drop) }
            }));
            let failed = reentering
                .await
                .expect_err("a carried exclusive re-entry beside the shared lease fails");
            assert_eq!(
                (panic_text(failed).contains(nested), start.elapsed()),
                (true, Duration::ZERO),
                "(fails as a nested admission, the time)"
            );

            // The count is checked before the re-entry looks at its
            // deadline: a cutoff already passed still fails as nested.
            let passed = tokio::spawn(carry({
                let fenced = Arc::clone(&fenced);
                async move {
                    fenced
                        .reenter_exclusive(Op::Move, Some(Instant::now()))
                        .await
                        .map(drop)
                }
            }));
            let failed = passed.await.expect_err(
                "a carried exclusive re-entry past its cutoff beside the shared lease fails",
            );
            assert!(
                panic_text(failed).contains(nested),
                "fails as a nested admission before it looks at its deadline"
            );
            drop(shared);
        })
        .await;

        let unscoped = tokio::spawn({
            let fenced = Arc::clone(&fenced);
            async move { fenced.reenter_exclusive(Op::Move, None).await.map(drop) }
        });
        let failed = unscoped
            .await
            .expect_err("an exclusive re-entry with no operation scope fails");
        assert!(
            panic_text(failed).contains("ran with no operation scope"),
            "fails as an admission with none does"
        );

        let left = (holds_no_lease(&gate), gate.fences().covers("notes/a.md"));
        drop(fenced);
        assert_eq!(
            (left, gate.fences().is_empty()),
            ((true, true), true),
            "((no lease held, the prefix fenced) at the end, no fence once the value drops)"
        );
    }

    /// An exclusive re-entry dropped while it waits for its next try holds
    /// nothing: aborted a few ticks in beside another operation's shared
    /// lease, it leaves nothing held but the fence once that lease drops,
    /// and the same value re-enters exclusive at once, in one attempt.
    #[tokio::test(start_paused = true)]
    async fn an_exclusive_reentry_dropped_while_it_waits_for_its_next_try_holds_nothing() {
        let gate = PathGate::enabled();
        let fenced = Arc::new(turned(&gate, PLANNED).await);
        let shared =
            top_level(gate.admit(Op::Read, gate.test_generation(), keys(&["other.md"]), None))
                .await
                .expect("admitted");
        let reentering = spawn_exclusive(&fenced);
        tokio::time::sleep(RETRY_PACE * 3 + RETRY_PACE / 2).await;
        let trying = !reentering.is_finished();
        reentering.abort();
        let aborted = reentering.await.is_err_and(|error| error.is_cancelled());
        drop(shared);
        let dropped = (holds_no_lease(&gate), gate.fences().covers("notes/a.md"));
        let (start, before) = (Instant::now(), gate.test_attempts());
        let again = top_level(fenced.reenter_exclusive(Op::Move, None))
            .await
            .map(drop);
        let again = (again, start.elapsed(), gate.test_attempts() - before);
        assert_eq!(
            (trying, aborted, dropped, again),
            (true, true, (true, true), (Ok(()), Duration::ZERO, 1)),
            "(still trying a few ticks in, aborted, (no lease held, the prefix fenced) once the \
             shared lease drops, (the answer, the time, the attempts) of the next re-entry)"
        );
    }

    /// The provisional folders: a folder is settled for a mark only while no
    /// hold names it and no hold of a folder was let go since the mark. A
    /// hold of `t` and `t/tasks` leaves `t/tasks` unsettled and `u` settled; a
    /// second hold of `t/tasks`, taken and let go, leaves it unsettled for a
    /// mark taken after that, by the first hold; once the first is let go too,
    /// it is unsettled for a mark taken before that release and settled for
    /// one taken after; and a hold of no folder, taken and let go, moves no
    /// mark.
    #[test]
    fn a_provisional_folder_is_settled_only_with_no_hold_and_no_release_since_a_mark() {
        let folders = Arc::new(super::ProvisionalFolders::default());
        let names = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        let mark = folders.mark();
        let first = folders.hold(&names(&["t", "t/tasks"]));
        let first_held = (
            folders.settled_since(mark, &names(&["t/tasks"])),
            folders.settled_since(mark, &names(&["u"])),
        );
        let second = folders.hold(&names(&["t/tasks"]));
        drop(second);
        let after_second = folders.mark();
        let second_let_go = folders.settled_since(after_second, &names(&["t/tasks"]));
        drop(first);
        let after_first = folders.mark();
        let first_let_go = (
            folders.settled_since(after_second, &names(&["t/tasks"])),
            folders.settled_since(after_first, &names(&["t/tasks"])),
        );
        drop(folders.hold(&[]));
        let none_let_go = (
            folders.mark() == after_first,
            folders.settled_since(after_first, &names(&["t", "t/tasks"])),
        );
        assert_eq!(
            (first_held, second_let_go, first_let_go, none_let_go),
            ((false, true), false, (false, true), (true, true)),
            "((the first held: t/tasks settled, u settled), the second let go: t/tasks settled \
             for a mark after it, (the first let go: t/tasks settled for a mark before it, for \
             one after it), (a hold of no folder let go: the mark unmoved, t and t/tasks still \
             settled))"
        );
    }

    /// One hold of several folders names each of them: while a hold of `t`
    /// and `t/tasks` lives, a fresh mark is not settled for `u` beside
    /// `t/tasks`, in either order, nor for `t` alone, and is for `u` alone and
    /// for no folder. An empty list answers by the mark alone: once the hold
    /// is let go it is settled for the mark of then and not for a mark from
    /// before that release.
    #[test]
    fn a_provisional_hold_of_several_folders_names_each_of_them() {
        let folders = Arc::new(super::ProvisionalFolders::default());
        let names = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        let held = folders.hold(&names(&["t", "t/tasks"]));
        let mark = folders.mark();
        let while_held = (
            folders.settled_since(mark, &names(&["u", "t/tasks"])),
            folders.settled_since(mark, &names(&["t/tasks", "u"])),
            folders.settled_since(mark, &names(&["t"])),
            folders.settled_since(mark, &names(&["u"])),
            folders.settled_since(mark, &[]),
        );
        drop(held);
        let let_go = (
            folders.settled_since(folders.mark(), &[]),
            folders.settled_since(mark, &[]),
        );
        assert_eq!(
            (while_held, let_go),
            ((false, false, false, true, true), (true, false)),
            "((while the hold lives: u and t/tasks, t/tasks and u, t, u, no folder), (the hold \
             let go: no folder for a mark of then, for the mark from before the release))"
        );
    }

    /// A test state's cell holds no workspace and the tenant owes it no
    /// reopen, so a snapshot of it is missing.
    #[test]
    fn a_snapshot_of_an_empty_cell_is_missing() {
        let state = make_test_state(false);

        assert!(matches!(
            state.workspace.snapshot(),
            Err(super::StateAccessError::Missing)
        ));
    }

    /// How long the contention test's writer holds the cell if the test
    /// never releases it. Reaching it means the access parked the runtime's
    /// only thread on the writer, and the test fails.
    const WRITER_WATCHDOG: Duration = Duration::from_secs(30);

    /// A held writer makes a snapshot ([`TenantWorkspace::snapshot`]) answer
    /// `Busy` without parking the runtime's only thread: the access and an
    /// unrelated task both finish while the writer still holds the cell, and
    /// the test releases the writer only after both have. A watchdog thread
    /// releases it in the test's place after [`WRITER_WATCHDOG`], and the
    /// test then fails.
    #[tokio::test(flavor = "current_thread")]
    async fn a_snapshot_answers_busy_while_a_writer_holds_the_cell() {
        let state = make_test_state(false);
        let cell = state.workspace.test_cell();
        let (held_tx, held_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let writer = std::thread::spawn(move || {
            let _guard = cell.blocking_write();
            held_tx.send(()).expect("report the held writer");
            // The test or the watchdog sends the release; a test that
            // panics first drops its sender, which releases it as well.
            let _ = release_rx.recv();
        });
        held_rx.recv().expect("the writer holds the workspace cell");

        let rescued = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let watchdog = std::thread::spawn({
            let rescued = rescued.clone();
            let release_tx = release_tx.clone();
            move || {
                if let Err(mpsc::RecvTimeoutError::Timeout) = done_rx.recv_timeout(WRITER_WATCHDOG)
                {
                    rescued.store(true, Ordering::SeqCst);
                    let _ = release_tx.send(());
                }
            }
        });

        // The access is spawned first, so an access that blocks parks the
        // only runtime thread before the unrelated task can run.
        let access_state = state.clone();
        let access = tokio::spawn(async move { access_state.workspace.snapshot().map(|_| ()) });
        let progress = tokio::spawn(tokio::task::yield_now());
        let access = access.await.expect("access task");
        progress.await.expect("unrelated task");
        let _ = done_tx.send(());
        let _ = release_tx.send(());
        writer.join().expect("workspace cell writer");
        watchdog.join().expect("writer watchdog");

        assert!(
            !rescued.load(Ordering::SeqCst),
            "the watchdog released the writer: the access waited for it instead of \
             answering busy (access: {access:?})"
        );
        assert!(
            matches!(access, Err(super::StateAccessError::Busy)),
            "a held writer makes the access answer busy: {access:?}"
        );
    }

    /// A write guard held on the test's thread makes the snapshot's one
    /// `try_read` fail, so it is busy.
    #[test]
    fn a_snapshot_of_a_held_cell_is_busy() {
        let state = make_test_state(false);
        let cell = state.workspace.test_cell();
        let _writer = cell.blocking_write();

        assert!(matches!(
            state.workspace.snapshot(),
            Err(super::StateAccessError::Busy)
        ));
    }
}

//! The owner outlives the response, including a client that disconnected
//! between publication and the last storage barrier.

use super::filter::Coverage;
use super::MoveTable;
use crate::path_gate::{doc_sessions::recovery::GoneFiles, Busy, Lease};
use chan_workspace::{HeldMove, MoveReplay, PublishedMove, RenamePlan, SealedMove, Workspace};
use std::collections::BTreeMap;

mod groups;
use groups::{Fill, Group};
use std::sync::{Arc, Mutex};

use super::transaction::{Carries, Item, Landing};
use crate::path_gate::{
    collab_sessions::RecoveryNotice, FencedPaths, Op, ParentGrant, TenantWorkspace,
};

pub(in crate::path_gate) enum Debt {
    Abort(Box<SealedMove>, Carries),
    Restore(Carries),
    Inspect(Carries),
    Install(Box<Landing>),
}

impl Debt {
    /// One fresh, bounded Shared pass. Include the exact parent keys only
    /// when unwinding private names. Completed restorations leave the debt,
    /// so a retry never inserts the same editor twice.
    pub(in crate::path_gate) async fn abort_pass(self, item: &Item<'_>) -> Result<(), Self> {
        let (mut keys, carries) = match &self {
            Self::Abort(_, carries) => (item.grant.keys(), carries),
            Self::Restore(carries) => (Vec::new(), carries),
            _ => return Err(self),
        };
        let docs = (32 - keys.len()).min(carries.documents.len());
        let drawings = (32 - keys.len() - docs).min(carries.drawings.len());
        keys.extend(
            carries
                .documents
                .iter()
                .rev()
                .take(docs)
                .map(|d| d.path().into()),
        );
        keys.extend(
            carries
                .drawings
                .iter()
                .rev()
                .take(drawings)
                .map(|d| d.path().into()),
        );
        if keys.is_empty() {
            return Ok(());
        }
        let Ok(lease) = item
            .fenced
            .reenter_subset(item.op, keys, item.grant, None)
            .await
        else {
            return Err(self);
        };
        let mut carries = match self {
            Self::Abort(sealed, carries) => {
                let ws = item.ws.clone();
                let cover = lease.share();
                let result = tokio::task::spawn_blocking(move || {
                    let _cover = cover;
                    sealed.unwind(&ws)
                })
                .await;
                match result {
                    Ok(Ok(())) => carries,
                    // Only this value can still prove ownership of a
                    // placeholder when its record's barrier failed.
                    Ok(Err(chan_workspace::MoveFault::Uncertain { sealed, .. })) => {
                        return Err(Self::Abort(sealed, carries))
                    }
                    _ => return Err(Self::Inspect(carries)),
                }
            }
            Self::Restore(carries) => carries,
            other => return Err(other),
        };
        let batch = Carries {
            documents: carries.documents.split_off(carries.documents.len() - docs),
            drawings: carries
                .drawings
                .split_off(carries.drawings.len() - drawings),
        };
        if batch.restore(item.tenant, item.fenced).is_err() {
            carries.documents.extend(batch.documents);
            carries.drawings.extend(batch.drawings);
        }
        if carries.documents.is_empty() && carries.drawings.is_empty() {
            Ok(())
        } else {
            Err(Self::Restore(carries))
        }
    }
}

pub(in crate::path_gate) struct Pending {
    id: String,
    from: String,
    to: String,
    generation: u64,
    stalled: u8,
    debt: Debt,
    grant: ParentGrant,
    fenced: Arc<FencedPaths>,
}

impl Pending {
    pub(in crate::path_gate) fn new(
        id: String,
        plan: &RenamePlan,
        fenced: FencedPaths,
        grant: ParentGrant,
        debt: Debt,
        generation: u64,
    ) -> Self {
        Self {
            id,
            from: plan.from_path().to_owned(),
            to: plan.to_path().to_owned(),
            generation,
            stalled: 0,
            debt,
            grant,
            fenced: Arc::new(fenced),
        }
    }

    async fn advance(mut self, tenant: &TenantWorkspace, ws: &Arc<Workspace>) -> Option<Self> {
        let item = Item {
            tenant,
            ws,
            fenced: &self.fenced,
            grant: &self.grant,
            op: Op::Recover,
            cutoff: None,
        };
        let result = match self.debt {
            Debt::Install(mut landing) => landing
                .finish(&item)
                .await
                .map_err(|_| Debt::Install(landing)),
            Debt::Inspect(carries) => match inspect_publication(&item, &self.id).await {
                Some(Inspection::Landed(cursor, lease)) => {
                    drop(lease);
                    let root = cursor.intent().declares_history();
                    let mut landing = Box::new(Landing::new(*cursor, carries, root));
                    landing
                        .finish(&item)
                        .await
                        .map_err(|_| Debt::Install(landing))
                }
                Some(Inspection::Restored) => Debt::Restore(carries).abort_pass(&item).await,
                Some(Inspection::Held) => {
                    for carry in carries.drawings {
                        carry.close_held();
                    }
                    Ok(())
                }
                None => Err(Debt::Inspect(carries)),
            },
            other => other.abort_pass(&item).await,
        };
        if let Err(debt) = result {
            self.debt = debt;
            self.stalled = self.stalled.saturating_add(1);
            if self.stalled == 3 {
                tracing::warn!(intent_id=%self.id,from=%self.from,to=%self.to,"move recovery stalled");
            }
            return Some(self);
        }
        drop(self.fenced);
        tenant.scenes.release_boards(&self.id);
        tenant.docs.wake_docs();
        tenant.scenes.wake_scenes();
        None
    }
}

fn held_keys(held: &chan_workspace::HeldMove) -> Vec<(String, String)> {
    held.paths()
        .iter()
        .filter(|path| path.phase != chan_workspace::HeldPhase::Released)
        .flat_map(|path| [path.path.clone(), path.new_path.clone()])
        .chain(held.debts().iter().map(|debt| debt.path().to_owned()))
        .map(|path| (path, held.intent_id().to_owned()))
        .collect()
}

pub(in crate::path_gate) async fn run(
    tenant: TenantWorkspace,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    // Empty stores need no extra admission at startup. Open and refill
    // signal a first pass only when replay left work behind.
    let period = std::time::Duration::from_secs(30);
    let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = shutdown.wait_for(|stop| *stop) => return,
            _ = tenant.recovery.opened.notified() => {}
            _ = timer.tick() => {}
        }
        crate::path_gate::top_level(tenant.recovery.tick(&tenant)).await;
    }
}

pub(in crate::path_gate) enum Inspection {
    Landed(Box<PublishedMove>, Lease),
    Restored,
    Held,
}

async fn retry(ws: &Arc<Workspace>, id: &str, lease: &Lease) -> Option<MoveReplay> {
    let (ws, id, cover) = (ws.clone(), id.to_owned(), lease.share());
    let replay = tokio::task::spawn_blocking(move || {
        let _cover = cover;
        MoveReplay::retry(&ws, &id)
    })
    .await
    .ok()?
    .ok()?;
    (replay.unreadable.is_empty()
        && replay.live.is_empty()
        && replay
            .pending
            .iter()
            .all(|p| p.cause() == chan_workspace::PendingCause::OpenKept))
    .then_some(replay)
}

fn hold(item: &Item<'_>, generation: u64, held: HeldMove, lost: bool) -> Result<(), Busy> {
    item.fenced.claim().hold(generation, &held_keys(&held))?;
    let id = held.intent_id();
    // Publish the board stop before the owner can retire it. A
    // restored source can owe private names without losing its board.
    if lost {
        item.tenant.scenes.hold_boards(id);
    }
    item.tenant.recovery.lock().held.insert(id.to_owned(), held);
    Ok(())
}

pub(in crate::path_gate) async fn inspect_publication(
    item: &Item<'_>,
    id: &str,
) -> Option<Inspection> {
    let lease = item.transition().await.ok()?;
    let mut replay = retry(item.ws, id, &lease).await?;
    if let Some(cursor) = replay.resumed.pop() {
        return Some(Inspection::Landed(Box::new(cursor), lease));
    }
    if let Some(held) = replay.held.pop() {
        hold(item, lease.generation(), held, replay.restored.is_empty()).ok()?;
        if replay.restored.is_empty() {
            return Some(Inspection::Held);
        }
    }
    (!replay.restored.is_empty()).then_some(Inspection::Restored)
}

#[derive(Default)]
struct State {
    generation: u64,
    unreadable: Option<String>,
    // A retry moves the queues out of the mutex for I/O. Keep the last
    // completed pass's warnings visible until the new result is known.
    stalled: Vec<RecoveryNotice>,
    groups: Vec<Group>,
    live: Vec<Pending>,
    held: BTreeMap<String, HeldMove>,
}

#[derive(Default)]
pub(in crate::path_gate) struct Owner {
    state: Mutex<State>,
    running: tokio::sync::Mutex<usize>,
    opened: tokio::sync::Notify,
}

/// The first recovery pass needs a readable cell and an open gate.
pub(in crate::path_gate) struct WakeOnDrop(Arc<Owner>);

impl Drop for WakeOnDrop {
    fn drop(&mut self) {
        self.0.opened.notify_one();
    }
}

impl Owner {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(in crate::path_gate) fn take(&self, pending: Pending) {
        self.lock().live.push(pending);
    }

    pub(in crate::path_gate) fn notices(&self) -> Vec<RecoveryNotice> {
        let state = self.lock();
        state
            .stalled
            .iter()
            .cloned()
            .chain(
                state
                    .unreadable
                    .iter()
                    .map(|file| RecoveryNotice::MoveStuck {
                        intent: "unreadable move store".to_owned(),
                        path: file.clone(),
                        destination: String::new(),
                    }),
            )
            .collect()
    }

    /// At startup the worker only starts once the gate is open.
    pub(in crate::path_gate) fn open(self: &Arc<Self>, tenant: &TenantWorkspace) {
        drop(self.prepare_open(tenant));
    }

    /// Claim under opening exclusion, after both loaders, before the
    /// first ordinary admission. The caller releases the wake after the
    /// cell writer. Unclaimed groups retain their pending filter entries.
    pub(in crate::path_gate) fn prepare_open(
        self: &Arc<Self>,
        tenant: &TenantWorkspace,
    ) -> Option<WakeOnDrop> {
        let mut state = self.lock();
        let generation = state.generation;
        if tenant.gate.generation() != generation {
            return None;
        }
        for group in &mut state.groups {
            if group.claim(tenant, generation, false).is_err() {
                tracing::warn!("cannot acquire a pending move group");
            }
        }
        (!state.groups.is_empty() || !state.live.is_empty() || !state.held.is_empty())
            .then(|| WakeOnDrop(self.clone()))
    }

    fn install(state: &mut State, generation: u64, fill: Fill) {
        *state = State {
            generation,
            groups: fill.groups,
            held: fill
                .held
                .into_iter()
                .map(|h| (h.intent_id().to_owned(), h))
                .collect(),
            ..State::default()
        };
    }

    pub(in crate::path_gate) async fn tick(&self, tenant: &TenantWorkspace) {
        let Ok(mut turn) = self.running.try_lock() else {
            return;
        };
        let (generation, true) = tenant.gate.sampled() else {
            return;
        };
        let Ok((ws, _)) = tenant.snapshot() else {
            return;
        };
        if tenant.gate.filter.unreadable() {
            if let Err(Busy) = repair(tenant, &ws, generation).await {
                tracing::warn!("move recovery still waits for a readable store");
            }
            return;
        }
        let (live, groups, held) = {
            let mut state = self.lock();
            if state.generation != generation {
                return;
            }
            (
                std::mem::take(&mut state.live),
                std::mem::take(&mut state.groups),
                std::mem::take(&mut state.held),
            )
        };
        for pending in live {
            if pending.generation == generation {
                if let Some(remains) = pending.advance(tenant, &ws).await {
                    self.take(remains);
                }
            }
        }
        for group in groups {
            if let Some(remains) = group.advance(tenant, &ws, generation).await {
                let mut state = self.lock();
                if state.generation == generation {
                    state.groups.push(remains);
                }
            }
        }
        {
            let mut state = self.lock();
            if state.generation != generation {
                return;
            }
            state.stalled = state
                .live
                .iter()
                .filter(|pending| pending.stalled >= 3)
                .map(|pending| RecoveryNotice::MoveStuck {
                    intent: pending.id.clone(),
                    path: pending.from.clone(),
                    destination: pending.to.clone(),
                })
                .chain(state.groups.iter().flat_map(Group::notices))
                .collect();
        }
        *turn = turn.wrapping_add(1);
        for (id, held) in held {
            let next = retire(tenant, &ws, generation, &held, *turn)
                .await
                .unwrap_or(Some(held));
            if let Some(next) = next {
                let mut state = self.lock();
                if state.generation == generation {
                    state.held.insert(id, next);
                }
            }
        }
        let Ok(lease) = tenant
            .gate
            .admit(Op::Recover, generation, vec![], None)
            .await
        else {
            return;
        };
        let pruned = tokio::task::spawn_blocking(move || {
            let _lease = lease;
            ws.move_store()?
                .prune_done(std::time::SystemTime::now())
                .into_result()
        })
        .await;
        if !matches!(pruned, Ok(Ok(_))) {
            tracing::warn!("could not prune expired move redirects");
        }
    }
}

/// A decision that was visible on a previous pass is insufficient for
/// retirement. Reprove its barrier and any outstanding Open removal.
async fn retire(
    tenant: &TenantWorkspace,
    ws: &Arc<Workspace>,
    generation: u64,
    prior: &HeldMove,
    start: usize,
) -> Result<Option<HeldMove>, Busy> {
    let lease = tenant
        .gate
        .admit(Op::Recover, generation, vec![], None)
        .await?;
    if !tenant.gate.open_in(generation) {
        return Err(Busy);
    }
    let id = prior.intent_id();
    let mut replay = retry(ws, id, &lease).await.ok_or(Busy)?;
    if !replay.pending.is_empty() {
        return Err(Busy);
    }
    let next = if let Some(held) = replay.held.pop() {
        if held.open() != prior.open() {
            return Err(Busy);
        }
        let workspace = ws.clone();
        let cover = lease.share();
        let docs = tenant.docs.clone();
        let released = held_keys(prior).is_empty();
        tokio::task::spawn_blocking(move || {
            let _cover = cover;
            if released {
                workspace.move_store()?.remove_held(&held).into_result()?;
                return Ok(None);
            }
            super::held::retire(&workspace, held, &docs, start).map(Some)
        })
        .await
        .map_err(|_| Busy)?
        .map_err(|e| {
            tracing::warn!(intent_id=id, %e, "cannot retire held move");
            Busy
        })?
    } else if held_keys(prior).is_empty() {
        None
    } else {
        return Err(Busy);
    };
    let remaining = next.as_ref().map(held_keys).unwrap_or_default();
    let released: Vec<_> = held_keys(prior)
        .into_iter()
        .filter(|p| !remaining.contains(p))
        .map(|(p, _)| p)
        .collect();
    if !released.is_empty() {
        tenant
            .docs
            .histories
            .release_held(generation, id, &released)?;
    }
    if !released.is_empty() || next.is_none() {
        tenant
            .scenes
            .release_held_boards(id, &released, next.is_none());
    }
    Ok(next)
}

async fn read(ws: &Arc<Workspace>, lease: Lease) -> Result<Fill, String> {
    let ws = ws.clone();
    let replay = tokio::task::spawn_blocking(move || {
        let _lease = lease;
        ws.replay_moves()
    })
    .await
    .ok()
    .and_then(Result::ok)
    .ok_or_else(|| "moves".to_owned())?;
    if let Some(file) = replay.unreadable.first() {
        return Err(file.clone());
    }
    if !replay.live.is_empty() {
        return Err("moves".to_owned());
    }
    Ok(Fill::new(replay))
}

/// Replay precedes the inventory. Pending prefixes stay in the filter
/// through both loaders and the root fence needed to reopen the cell.
pub(in crate::path_gate) async fn load(
    tenant: &TenantWorkspace,
    ws: &Arc<Workspace>,
    generation: u64,
) -> bool {
    let gate = &tenant.gate;
    let Ok(lease) = gate.admit(Op::Recover, generation, vec![], None).await else {
        return false;
    };
    let result = read(ws, lease.share()).await;
    if gate.generation() != generation {
        return false;
    }
    let fill = match result {
        Ok(fill) => fill,
        Err(file) => {
            tracing::warn!(%file, "move recovery store is unreadable");
            gate.moves.replace(&[]);
            gate.filter.replace(generation, vec![], Some(file.clone()));
            *tenant.recovery.lock() = State {
                generation,
                unreadable: Some(file),
                ..State::default()
            };
            return false;
        }
    };
    if !gate
        .filter
        .replace_with_intents(generation, fill.coverage(), None, fill.intents())
    {
        return false;
    }
    gate.moves.exchange(&fill.table);
    Owner::install(&mut tenant.recovery.lock(), generation, fill);
    true
}

async fn repair(
    tenant: &TenantWorkspace,
    ws: &Arc<Workspace>,
    generation: u64,
) -> Result<(), Busy> {
    let gate = &tenant.gate;
    let mut fill = {
        let lease = gate.admit(Op::Recover, generation, vec![], None).await?;
        if !gate.open_in(generation) {
            return Err(Busy);
        }
        read(ws, lease).await.map_err(|_| Busy)?
    };
    let pass = gate
        .filter
        .begin_repair(generation, fill.coverage(), fill.intents())
        .ok_or(Busy)?;
    let index = tenant.docs.histories.clone();
    let workspace = ws.clone();
    let lease = gate.admit_repair(&pass, vec![]).await?;
    let pass = tokio::task::spawn_blocking(move || {
        let _lease = lease;
        index.inventory_repair(&workspace, &pass).map(|_| pass)
    })
    .await
    .map_err(|_| Busy)?
    .map_err(|_| Busy)?;
    let docs = tenant
        .docs
        .stage_recoveries(ws, &pass, &fill.table)
        .await
        .map_err(|e| {
            tracing::warn!(%e, "cannot repair document sessions");
            Busy
        })?;
    let scenes = tenant
        .scenes
        .stage_recoveries(ws, GoneFiles::Draft, generation, &pass)
        .await
        .map_err(|e| {
            tracing::warn!(%e, "cannot repair drawing sessions");
            Busy
        })?;
    // Even with no pending group, close cannot enter between a map
    // insertion and the last filter change (or their rollback).
    let lease = gate.admit_repair(&pass, vec![]).await?;
    let mut exchanged = false;
    let result = (|| {
        for group in &mut fill.groups {
            group.claim(tenant, generation, true)?;
        }
        gate.moves.exchange(&fill.table);
        exchanged = true;
        for doc in &docs {
            tenant.docs.register_doc(doc).map_err(|_| Busy)?;
        }
        tenant.scenes.register_staged(&scenes).map_err(|_| Busy)?;
        // A request admitted just after the filter changes may already
        // have debt to transfer. It must see the new generation's owner.
        let owner = tenant.recovery.lock();
        pass.finish(&lease)?;
        Ok::<_, Busy>(owner)
    })();
    let Ok(mut owner) = result else {
        tenant.scenes.unwind_staged(&scenes);
        for doc in &docs {
            tenant.docs.unwind_doc(doc);
        }
        if exchanged {
            gate.moves.exchange(&fill.table);
        }
        for group in fill.groups.iter_mut().rev() {
            group.unwind();
        }
        return Err(Busy);
    };
    Owner::install(&mut owner, generation, fill);
    drop(owner);
    tenant.docs.recovered(&docs);
    drop(lease);
    tenant.docs.wake_docs();
    tenant.scenes.wake_scenes();
    Ok(())
}

//! The owner outlives the response, including a client that disconnected
//! between publication and the last storage barrier.

use chan_workspace::{RenamePlan, SealedMove, Workspace};
use std::sync::{Arc, Mutex};

use super::transaction::{Carries, Item, Landing};
use crate::path_gate::{
    collab_sessions::RecoveryNotice, FencedPaths, Lease, Op, ParentGrant, TenantWorkspace,
};

pub(in crate::path_gate) enum Debt {
    Abort(Box<SealedMove>, Carries),
    Restore(Carries),
    Inspect(Carries),
    Install(Box<Landing>),
}

impl Debt {
    pub(in crate::path_gate) async fn abort(
        self,
        tenant: &TenantWorkspace,
        workspace: &Arc<Workspace>,
        fenced: &FencedPaths,
        lease: Lease,
    ) -> Result<(), Self> {
        let carries = match self {
            Self::Abort(sealed, carries) => {
                let ws = workspace.clone();
                let cover = lease.share();
                let result = tokio::task::spawn_blocking(move || {
                    let _cover = cover;
                    sealed.unwind(&ws)
                })
                .await;
                if !matches!(result, Ok(Ok(()))) {
                    return Err(Self::Inspect(carries));
                }
                carries
            }
            Self::Restore(carries) => carries,
            other => return Err(other),
        };
        carries
            .restore(tenant, fenced)
            .map_err(|_| Self::Restore(carries))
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
            Debt::Inspect(carries) => {
                let Ok(lease) = item.transition().await else {
                    self.debt = Debt::Inspect(carries);
                    return Some(self);
                };
                let workspace = ws.clone();
                let replay = tokio::task::spawn_blocking(move || {
                    let _lease = lease;
                    workspace.replay_moves()
                })
                .await;
                match replay {
                    Ok(Ok(replay)) if replay.unreadable.is_empty() => {
                        if let Some(cursor) = replay
                            .resumed
                            .into_iter()
                            .find(|v| v.intent().intent_id() == self.id)
                        {
                            let root = cursor.intent().declares_history();
                            let mut landing = Box::new(Landing::new(cursor, carries, root));
                            landing
                                .finish(&item)
                                .await
                                .map_err(|_| Debt::Install(landing))
                        } else if replay.restored.iter().any(|v| v.intent_id() == self.id) {
                            carries
                                .restore(tenant, &self.fenced)
                                .map_err(|_| Debt::Restore(carries))
                        } else if let Some(held) =
                            replay.held.iter().find(|v| v.intent_id() == self.id)
                        {
                            let paths = held_keys(held);
                            self.fenced
                                .claim()
                                .hold(self.generation, &paths)
                                .map_err(|_| Debt::Inspect(carries))
                        } else {
                            Err(Debt::Inspect(carries))
                        }
                    }
                    _ => Err(Debt::Inspect(carries)),
                }
            }
            other => match item.transition().await {
                Ok(lease) => other.abort(tenant, ws, &self.fenced, lease).await,
                Err(_) => Err(other),
            },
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

#[derive(Default)]
pub(in crate::path_gate) struct Owner {
    live: Mutex<Vec<Pending>>,
}

impl Owner {
    pub(in crate::path_gate) fn take(&self, pending: Pending) {
        self.live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(pending);
    }

    pub(in crate::path_gate) fn notices(&self) -> Vec<RecoveryNotice> {
        self.live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|pending| pending.stalled >= 3)
            .map(|pending| RecoveryNotice::MoveStuck {
                intent: pending.id.clone(),
                path: pending.from.clone(),
                destination: pending.to.clone(),
            })
            .collect()
    }

    async fn tick(&self, tenant: &TenantWorkspace) {
        let (generation, true) = tenant.gate.sampled() else {
            return;
        };
        let Ok((workspace, _)) = tenant.snapshot() else {
            return;
        };
        let live = std::mem::take(&mut *self.live.lock().unwrap_or_else(|e| e.into_inner()));
        for pending in live {
            if pending.generation == generation {
                if let Some(remains) = pending.advance(tenant, &workspace).await {
                    self.take(remains);
                }
            }
        }
    }
}

pub(in crate::path_gate) async fn run(
    tenant: TenantWorkspace,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut timer = tokio::time::interval(std::time::Duration::from_secs(30));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = shutdown.wait_for(|stop| *stop) => return,
            _ = timer.tick() => {}
        }
        crate::path_gate::entry(tenant.recovery.tick(&tenant)).await;
    }
}

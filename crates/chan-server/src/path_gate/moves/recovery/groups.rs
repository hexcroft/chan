//! Decisions can share endpoints. Keep every member's obligations, even
//! when the current union could be represented by fewer prefixes.

use super::*;
use crate::path_gate::{sorted, under};
use chan_workspace::{MoveIntent, PendingCause};

enum Action {
    Prove,
    Install(Box<Landing>),
    Refresh,
}

struct Member {
    inventory: MoveIntent,
    keys: Vec<String>,
    action: Action,
    stalled: u8,
}

impl Member {
    fn new(inventory: MoveIntent, action: Action) -> Self {
        let mut keys = vec![inventory.src().to_owned(), inventory.dst().to_owned()];
        if !inventory.is_done() {
            keys.extend(inventory.private_paths());
        }
        Self {
            inventory,
            keys,
            action,
            stalled: 0,
        }
    }

    fn id(&self) -> &str {
        self.inventory.intent_id()
    }
}

pub(super) struct Group {
    id: String,
    members: Vec<Member>,
    claim: Option<Arc<FencedPaths>>,
}

pub(super) struct Fill {
    pub groups: Vec<Group>,
    pub held: Vec<HeldMove>,
    pub table: Arc<MoveTable>,
}

impl Fill {
    pub fn new(replay: MoveReplay) -> Self {
        let table = Arc::new(MoveTable::default());
        table.replace(&replay.completed);
        let pending = replay
            .pending
            .into_iter()
            .filter(|p| p.cause() != PendingCause::OpenKept)
            .map(|p| Member::new(p.inventory().clone(), Action::Prove));
        let landed = replay.resumed.into_iter().map(|cursor| {
            let intent = cursor.intent().clone();
            let root = intent.declares_history();
            Member::new(
                intent,
                Action::Install(Box::new(Landing::new(cursor, Carries::default(), root))),
            )
        });
        Self {
            table,
            held: replay.held,
            groups: connected(pending.chain(landed).collect()),
        }
    }

    pub fn coverage(&self) -> Vec<(String, Coverage)> {
        let held = self
            .held
            .iter()
            .flat_map(held_keys)
            .map(|(key, id)| (key, Coverage::Held(id)));
        let pending = self.groups.iter().flat_map(|g| {
            g.prefixes()
                .into_iter()
                .map(|key| (key, Coverage::Pending(g.id.clone())))
        });
        held.chain(pending).collect()
    }

    pub fn intents(&self) -> impl Iterator<Item = &MoveIntent> {
        self.held.iter().map(HeldMove::open).chain(
            self.groups
                .iter()
                .flat_map(|g| g.members.iter().map(|m| &m.inventory)),
        )
    }
}

// Index each exact spelling before looking for ancestors so the result
// does not depend on move order or on component ordering in the locale.
fn connected(mut members: Vec<Member>) -> Vec<Group> {
    members.sort_by_key(|m| m.inventory.order());
    let mut parent: Vec<_> = (0..members.len()).collect();
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    let by_path: BTreeMap<_, _> = members
        .iter()
        .enumerate()
        .flat_map(|(i, m)| m.keys.iter().map(move |k| (k.as_str(), i)))
        .collect();
    for (i, m) in members.iter().enumerate() {
        for key in &m.keys {
            for p in crate::path_gate::moves::filter::ancestors(key) {
                if let Some(j) = by_path.get(p) {
                    let a = root(&mut parent, i);
                    let b = root(&mut parent, *j);
                    parent[a.max(b)] = a.min(b);
                }
            }
        }
    }
    let mut groups = BTreeMap::new();
    for (i, member) in members.into_iter().enumerate() {
        groups
            .entry(root(&mut parent, i))
            .or_insert_with(|| Group {
                id: member.id().to_owned(),
                members: Vec::new(),
                claim: None,
            })
            .members
            .push(member);
    }
    groups.into_values().collect()
}

impl Group {
    fn prefixes(&self) -> Vec<String> {
        sorted(
            self.members
                .iter()
                .flat_map(|m| m.keys.iter().cloned())
                .collect(),
        )
    }

    pub fn claim(
        &mut self,
        tenant: &TenantWorkspace,
        generation: u64,
        repairing: bool,
    ) -> Result<(), Busy> {
        let claim = tenant
            .docs
            .histories
            .claim_recovery(&self.prefixes(), &self.id)
            .ok_or(Busy)?;
        if !repairing {
            claim.open_recovery(generation, &self.id)?;
        }
        self.claim = Some(Arc::new(tenant.gate.recovery_fenced(claim, generation)));
        Ok(())
    }

    pub fn unwind(&mut self) {
        if let Some(fenced) = self.claim.take() {
            let fenced = Arc::into_inner(fenced).expect("a staged claim has one owner");
            fenced.into_claim().unwind(&self.id);
        }
    }

    pub fn notices(&self) -> impl Iterator<Item = RecoveryNotice> + '_ {
        self.members
            .iter()
            .filter(|m| m.stalled >= 3)
            .map(|m| RecoveryNotice::MoveStuck {
                intent: m.id().to_owned(),
                path: m.inventory.src().to_owned(),
                destination: m.inventory.dst().to_owned(),
            })
    }
    pub async fn advance(
        mut self,
        tenant: &TenantWorkspace,
        ws: &Arc<Workspace>,
        generation: u64,
    ) -> Option<Self> {
        if self.claim.is_none() {
            // A failed opening handoff still has filter coverage but no
            // fence to exclude a change of generation during this retry.
            let lease = tenant
                .gate
                .admit(Op::Recover, generation, vec![], None)
                .await;
            if lease.is_err() || self.claim(tenant, generation, false).is_err() {
                for member in &mut self.members {
                    member.stall();
                }
                return Some(self);
            }
        }
        let mut fenced = self.claim.take()?;
        let mut left: Vec<Member> = Vec::new();
        let mut members = std::mem::take(&mut self.members).into_iter();
        while let Some(mut member) = members.next() {
            let waits = !member.inventory.is_done()
                && left.iter().any(|earlier| {
                    earlier
                        .keys
                        .iter()
                        .any(|p| member.keys.iter().any(|q| under(p, q) || under(q, p)))
                });
            let remaining = left
                .iter()
                .chain(members.as_slice())
                .flat_map(|m| m.keys.iter().cloned())
                .collect::<Vec<_>>();
            if waits
                || member
                    .advance(tenant, ws, &fenced, generation, &remaining)
                    .await
                    .is_err()
            {
                member.stall();
                left.push(member);
                continue;
            }
            let partition = Arc::get_mut(&mut fenced).expect("all move jobs joined");
            partition
                .claim_mut()
                .keep_prefixes(&remaining)
                .expect("the remaining prefixes belonged to the group");
            tenant.docs.wake_docs();
            tenant.scenes.wake_scenes();
        }
        self.members = left;
        self.claim = Some(fenced);
        (!self.members.is_empty()).then_some(self)
    }
}

impl Member {
    fn stall(&mut self) {
        self.stalled = self.stalled.saturating_add(1);
        if self.stalled == 3 {
            tracing::warn!(
                intent_id = self.id(),
                from = self.inventory.src(),
                to = self.inventory.dst(),
                "move recovery stalled"
            );
        }
    }

    async fn advance(
        &mut self,
        tenant: &TenantWorkspace,
        ws: &Arc<Workspace>,
        fenced: &Arc<FencedPaths>,
        generation: u64,
        remaining: &[String],
    ) -> Result<(), Busy> {
        let (src, dst) = (self.inventory.src(), self.inventory.dst());
        let grant = fenced.grant(src, dst, &self.keys[2..])?;
        let item = Item {
            tenant,
            ws,
            fenced,
            grant: &grant,
            op: Op::Recover,
            cutoff: None,
        };
        if matches!(self.action, Action::Prove) {
            // A reproof can overlap a durable hold on the next hop.
            // Neither endpoint may be touched on the strength of the
            // older mapping. The group's claim excludes ordinary work.
            let lease = if self.inventory.is_done() {
                tenant
                    .gate
                    .admit(Op::Recover, generation, vec![], None)
                    .await?
            } else {
                item.transition().await.map_err(|_| Busy)?
            };
            let mut replay = retry(ws, self.id(), &lease).await.ok_or(Busy)?;
            if let Some(cursor) = replay.resumed.pop() {
                let root = cursor.intent().declares_history();
                self.action =
                    Action::Install(Box::new(Landing::new(cursor, Carries::default(), root)));
            } else {
                if let Some(held) = replay.held.pop() {
                    super::hold(&item, generation, held, replay.restored.is_empty())?;
                    if replay.restored.is_empty() {
                        return Ok(());
                    }
                }
                if let Some(done) = replay.completed.pop() {
                    tenant.gate.moves.publish(&done);
                } else if replay.restored.is_empty() && !self.inventory.is_done() {
                    return Err(Busy);
                }
                self.action = Action::Refresh;
            }
            self.stalled = 0;
        }
        match &mut self.action {
            Action::Install(landing) => landing.finish(&item).await.map_err(|_| Busy),
            Action::Refresh => refresh(&item, &self.keys[..2], remaining).await,
            Action::Prove => Err(Busy),
        }
    }
}

/// The opening scan skipped both subtrees. Reprove their current records,
/// including drawings and later occupants absent from the move's manifest.
/// Leave shared paths for the last member with a claim on them.
async fn refresh(item: &Item<'_>, endpoints: &[String], remaining: &[String]) -> Result<(), Busy> {
    use crate::path_gate::doc_sessions::recovery::{list_for_repair, RecoveryKind};

    let ready = |path: &str| {
        !remaining.iter().any(|key| under(path, key))
            && item.tenant.gate.filter.coverage(path).is_none()
    };
    for path in item.fenced.claim().deferred_paths(endpoints) {
        if !ready(&path) {
            continue;
        }
        let lease = item.share(vec![path.clone()]).await.map_err(|_| Busy)?;
        let docs = item.tenant.docs.clone();
        let ws = item.ws.clone();
        let fenced = item.fenced.clone();
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            if let Some(session) = docs.refresh_recovered(&ws, &path, fenced.claim())? {
                docs.register_doc(&session)?;
                docs.recovered(&[session]);
            }
            Ok::<_, chan_workspace::ChanError>(())
        })
        .await
        .map_err(|_| Busy)?
        .map_err(|_| Busy)?;
    }
    let ws = item.ws.clone();
    let drawings = tokio::task::spawn_blocking(move || list_for_repair(&ws, RecoveryKind::Scene))
        .await
        .map_err(|_| Busy)?
        .map_err(|_| Busy)?;
    for path in drawings {
        if !endpoints.iter().any(|key| under(&path, key)) || !ready(&path) {
            continue;
        }
        let lease = item.share(vec![path.clone()]).await.map_err(|_| Busy)?;
        let scenes = item.tenant.scenes.clone();
        let ws = item.ws.clone();
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            scenes.refresh_recovered(&ws, &path)
        })
        .await
        .map_err(|_| Busy)?
        .map_err(|_| Busy)?;
    }
    Ok(())
}

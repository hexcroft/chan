//! A move keeps the batch's prefix fences between passes. Only one item's
//! keys, including its exact parent keys, are locked again at a time.

use super::{
    doc_sessions::Claim, moves::filter::RepairPass, sorted, under, Admission, Arc, Busy,
    ExclusiveLease, FenceOwner, Fenced, FencedPaths, Fences, Instant, Lease, Op, OwnedFences,
    PathGate, ROOT_KEY,
};

/// The endpoint and private prefixes of one item, and the two parent
/// directories in which it may change names. A parent is never a prefix.
pub(super) struct ParentGrant {
    fences: Arc<Fences>,
    generation: u64,
    owner: FenceOwner,
    prefixes: Vec<String>,
    parents: [String; 2],
}

fn parent(path: &str) -> String {
    path.rsplit_once('/')
        .map_or(ROOT_KEY, |(p, _)| p)
        .to_owned()
}

impl ParentGrant {
    pub(super) fn keys(&self) -> Vec<String> {
        sorted(self.prefixes.iter().chain(&self.parents).cloned().collect())
    }

    fn belongs_to<C: OwnedFences>(&self, fenced: &Fenced<C>) -> bool {
        Arc::ptr_eq(&self.fences, &fenced.gate.fences)
            && self.owner == fenced.claim.owner()
            && self.generation == fenced.generation
            && {
                let raised = self.fences.raised();
                self.prefixes
                    .iter()
                    .all(|p| raised.owner(p) == Some(self.owner))
            }
    }

    pub(super) fn validate<C: OwnedFences>(
        &self,
        fenced: &Fenced<C>,
        keys: &[String],
        exclusive: bool,
    ) -> Result<(), Busy> {
        if !self.belongs_to(fenced) {
            return Err(Busy);
        }
        let mut item_key = false;
        for key in keys {
            if self.parents.contains(key) {
                continue;
            }
            // A shared pass may settle a file below a moved directory.
            // Even before a split, ownership alone cannot distinguish two
            // sibling items with the same parent.
            if !self.prefixes.contains(key)
                && (exclusive || !self.prefixes[..2].iter().any(|p| under(key, p)))
            {
                return Err(Busy);
            }
            item_key = true;
        }
        item_key.then_some(()).ok_or(Busy)
    }
}

impl FencedPaths {
    pub(super) fn claim(&self) -> &Claim {
        &self.claim
    }

    pub(super) fn claim_mut(&mut self) -> &mut Claim {
        &mut self.claim
    }

    pub(super) fn into_claim(self) -> Claim {
        self.claim
    }

    pub(super) fn extend(&mut self, private: &[String]) -> Result<(), Busy> {
        self.claim.extend(private)
    }

    pub(super) fn grant(
        &self,
        from: &str,
        to: &str,
        private: &[String],
    ) -> Result<ParentGrant, Busy> {
        let mut prefixes = vec![from.to_owned(), to.to_owned()];
        prefixes.extend_from_slice(private);
        let grant = ParentGrant {
            fences: Arc::clone(self.claim.fences()),
            generation: self.generation,
            owner: self.claim.owner(),
            prefixes,
            parents: [parent(from), parent(to)],
        };
        grant.belongs_to(self).then_some(grant).ok_or(Busy)
    }

    /// Transfer the pending item in place. A grant retained by the batch
    /// cannot follow the transferred fences to their new owner.
    pub(super) fn split(&mut self, mut grant: ParentGrant) -> Result<(Self, ParentGrant), Busy> {
        if !grant.belongs_to(self) {
            return Err(Busy);
        }
        let claim = self.claim.split(&grant.prefixes)?;
        grant.owner = claim.owner();
        let pending = self.gate.recovery_fenced(claim, self.generation);
        Ok((pending, grant))
    }

    pub(super) async fn reenter_subset(
        &self,
        op: Op,
        keys: Vec<String>,
        grant: &ParentGrant,
        cutoff: Option<Instant>,
    ) -> Result<Lease, Busy> {
        let keys = sorted(keys);
        if keys.len() > 32 {
            return Err(Busy);
        }
        self.gate
            .enter(
                op,
                self.generation,
                cutoff,
                Admission::Owner(self.claim.owner()),
                || Ok(keys.clone()),
                |keys| grant.validate(self, keys, false).map(|()| Some(())),
            )
            .await
            .map(|(lease, ())| lease)
            .map_err(|_| Busy)
    }

    pub(super) async fn reenter_exclusive_subset(
        &self,
        op: Op,
        keys: Vec<String>,
        grant: &ParentGrant,
        cutoff: Option<Instant>,
    ) -> Result<ExclusiveLease, Busy> {
        self.exclusive_keys(op, &sorted(keys), Some(grant), cutoff)
            .await
    }
}

impl PathGate {
    pub(super) fn recovery_fenced(self: &Arc<Self>, claim: Claim, generation: u64) -> FencedPaths {
        Fenced {
            claim,
            keys: Vec::new(),
            generation,
            gate: Arc::clone(self),
        }
    }

    pub(super) async fn admit_repair(
        self: &Arc<Self>,
        pass: &RepairPass,
        keys: Vec<String>,
    ) -> Result<Lease, Busy> {
        self.enter(
            Op::Recover,
            pass.generation,
            None,
            Admission::Repair(pass),
            || Ok::<_, Busy>(keys.clone()),
            |_| Ok(Some(())),
        )
        .await
        .map(|(lease, ())| lease)
        .map_err(|_| Busy)
    }
}

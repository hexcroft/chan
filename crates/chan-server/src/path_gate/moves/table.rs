//! Redirects are indexed by the old path and history together. Reusing a
//! path never makes its new document the destination of an older history.
use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use chan_workspace::{DoneMapping, Landed};

const KEPT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Debug, Clone)]
pub(in crate::path_gate) struct Carried {
    pub intent_id: String,
    pub epoch: String,
    pub landed: Landed,
}

#[derive(Debug, Clone)]
struct Hop {
    to: String,
    order: u64,
    completed: u64,
    carried: Carried,
}

impl Hop {
    fn live(&self, now: u64) -> bool {
        now.saturating_sub(self.completed) < KEPT.as_millis() as u64
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Default, Debug)]
struct Entries {
    version: u64,
    // Only the latest departure from each (path, epoch) can be followed.
    departures: HashMap<String, HashMap<String, Hop>>,
    targets: HashMap<String, HashMap<String, Hop>>,
}

impl Entries {
    fn record(&mut self, from: &str, hop: Hop) {
        let id = &hop.carried.epoch;
        let previous = self.departures.entry(from.to_owned()).or_default();
        if previous.get(id).is_some_and(|old| old.order >= hop.order) {
            return;
        }
        previous.insert(id.clone(), hop.clone());
        if let Some(targets) = self.targets.get_mut(from) {
            if targets.get(id).is_some_and(|old| old.order < hop.order) {
                targets.remove(id);
            }
        }
        // A recovered earlier leg can be reproved after a later one.
        if self
            .departures
            .get(&hop.to)
            .and_then(|rows| rows.get(id))
            .is_some_and(|later| later.order > hop.order)
        {
            return;
        }
        let targets = self.targets.entry(hop.to.clone()).or_default();
        if targets.get(id).is_none_or(|old| old.order < hop.order) {
            targets.insert(id.clone(), hop);
        }
    }

    fn add(&mut self, done: &DoneMapping) {
        for (from, to, epoch, landed) in done.lineages() {
            self.record(
                from,
                Hop {
                    to: to.into(),
                    order: done.order(),
                    completed: done.completed_at(),
                    carried: Carried {
                        intent_id: done.intent_id().into(),
                        epoch: epoch.into(),
                        landed: landed.clone(),
                    },
                },
            );
        }
    }
}

#[derive(Default, Debug)]
pub(in crate::path_gate) struct MoveTable(Mutex<Entries>);

impl MoveTable {
    fn lock(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(in crate::path_gate) fn version(&self) -> u64 {
        self.lock().version
    }

    pub(in crate::path_gate) fn publish(&self, done: &DoneMapping) {
        let mut table = self.lock();
        table.add(done);
        table.version = table.version.wrapping_add(1);
    }

    pub(in crate::path_gate) fn replace(&self, completed: &[DoneMapping]) {
        let mut next = Entries::default();
        for done in completed {
            next.add(done);
        }
        let mut table = self.lock();
        next.version = table.version.wrapping_add(1);
        *table = next;
    }

    /// Retain the old table until the repair can no longer roll back.
    pub(super) fn exchange(&self, staged: &Self) {
        let mut next = std::mem::take(&mut *staged.lock());
        {
            let mut live = self.lock();
            next.version = live.version.wrapping_add(1);
            std::mem::swap(&mut *live, &mut next);
        }
        *staged.lock() = next;
    }

    pub(in crate::path_gate) fn carried(&self, path: &str, epoch: Option<&str>) -> Option<Carried> {
        let time = now();
        self.lock()
            .targets
            .get(path)?
            .values()
            .filter(|h| h.live(time) && epoch.is_none_or(|e| h.carried.epoch == e))
            .max_by_key(|h| h.order)
            .map(|h| h.carried.clone())
    }

    /// A chain must move forward in durable order, including on a return
    /// to an earlier name. The caller separately verifies its final owner.
    pub(in crate::path_gate) fn follow(
        &self,
        path: &str,
        epoch: &str,
    ) -> Result<Option<(String, String)>, ()> {
        let table = self.lock();
        let time = now();
        let mut seen = HashSet::new();
        let mut at = path;
        let mut last: Option<&Hop> = None;
        while let Some(hop) = table.departures.get(at).and_then(|rows| rows.get(epoch)) {
            if !hop.live(time) || last.is_some_and(|prev| prev.order >= hop.order) {
                break;
            }
            if !seen.insert(&hop.carried.intent_id) {
                return Err(());
            }
            last = Some(hop);
            at = &hop.to;
        }
        Ok(last.map(|hop| (hop.to.clone(), hop.carried.intent_id.clone())))
    }

    #[cfg(test)]
    pub(in crate::path_gate) fn seed(&self, from: &str, to: &str, carried: Carried) {
        self.seed_aged(from, to, carried, Duration::ZERO);
    }

    #[cfg(test)]
    pub(in crate::path_gate) fn seed_aged(
        &self,
        from: &str,
        to: &str,
        carried: Carried,
        age: Duration,
    ) {
        let mut table = self.lock();
        table.version += 1;
        let order = table.version;
        table.record(
            from,
            Hop {
                to: to.into(),
                order,
                completed: now().saturating_sub(age.as_millis() as u64),
                carried,
            },
        );
    }
}

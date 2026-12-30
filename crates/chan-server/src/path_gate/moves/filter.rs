//! Prefixes whose durable move decision still owns the path. The filter is
//! independent of the tree lock so a refill can keep the gate closed while
//! ordinary recovery inspects unrelated paths.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chan_workspace::{MoveIntent, PartKind};

use crate::path_gate::{Busy, Lease, Refused};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Coverage {
    Pending(String),
    Held(String),
    Unreadable(String),
}

impl Coverage {
    pub(in crate::path_gate) fn refused<E>(self) -> Refused<E> {
        match self {
            Self::Held(intent) => Refused::Held(intent),
            Self::Pending(_) | Self::Unreadable(_) => Refused::Busy,
        }
    }
}

/// The ancestors include the exact spelling. A root key is exact only.
pub(in crate::path_gate) fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(path), |p| p.rsplit_once('/').map(|(parent, _)| parent))
}

/// Looking at the first key after the bare prefix can miss descendants:
/// `d-` and `d.` both sort between `d` and `d/x`.
pub(in crate::path_gate) fn descendant<'a, V>(
    map: &'a BTreeMap<String, V>,
    path: &str,
) -> Option<&'a V> {
    let start = format!("{path}/");
    map.range::<str, _>((
        std::ops::Bound::Included(start.as_str()),
        std::ops::Bound::Unbounded,
    ))
    .next()
    .filter(|(candidate, _)| candidate.starts_with(&start))
    .map(|(_, value)| value)
}

/// A pending chain may share a key with an independent held decision.
/// Removing its pending entry must leave that decision in force.
#[derive(Clone, Debug, Default)]
pub(in crate::path_gate) struct Entries {
    pending: BTreeMap<String, String>,
    held: BTreeMap<String, BTreeSet<String>>,
    unreadable: Option<String>,
    // A history between names in moves-tmp is absent from the ordinary scan.
    pub(in crate::path_gate) charges: BTreeMap<(String, String), u64>,
}

impl Entries {
    fn new<'a>(
        entries: Vec<(String, Coverage)>,
        unreadable: Option<String>,
        intents: impl IntoIterator<Item = &'a MoveIntent>,
    ) -> Self {
        let mut result = Self {
            unreadable,
            ..Self::default()
        };
        for (prefix, coverage) in entries {
            match coverage {
                Coverage::Pending(group) => {
                    result.pending.insert(prefix, group);
                }
                Coverage::Held(intent) => {
                    result.held.entry(prefix).or_default().insert(intent);
                }
                Coverage::Unreadable(file) => result.unreadable = Some(file),
            }
        }
        for intent in intents {
            for (source, target, part, bytes) in intent.history_charges() {
                if result.get(source, false).is_some() || result.get(target, false).is_some() {
                    let charge = result
                        .charges
                        .entry((source.to_owned(), target.to_owned()))
                        .or_default();
                    if part == PartKind::Tail {
                        *charge = (*charge).max(bytes);
                    }
                }
            }
        }
        result
    }

    pub(in crate::path_gate) fn get(&self, path: &str, overlap: bool) -> Option<Coverage> {
        if let Some(file) = &self.unreadable {
            return Some(Coverage::Unreadable(file.clone()));
        }
        lookup(&self.pending, path, overlap)
            .cloned()
            .map(Coverage::Pending)
            .or_else(|| {
                lookup(&self.held, path, overlap)
                    .and_then(BTreeSet::first)
                    .cloned()
                    .map(Coverage::Held)
            })
    }
}

fn lookup<'a, T>(map: &'a BTreeMap<String, T>, path: &str, overlap: bool) -> Option<&'a T> {
    ancestors(path).find_map(|p| map.get(p)).or_else(|| {
        if overlap {
            descendant(map, path)
        } else {
            None
        }
    })
}

#[derive(Debug, Default)]
struct State {
    generation: u64,
    version: u64,
    entries: Arc<Entries>,
}

#[derive(Debug, Default)]
pub(crate) struct MoveFilter(Mutex<State>);

impl MoveFilter {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn version(&self) -> u64 {
        self.lock().version
    }

    pub(in crate::path_gate) fn snapshot(&self) -> (u64, Arc<Entries>) {
        let state = self.lock();
        (state.version, Arc::clone(&state.entries))
    }

    pub(crate) fn unreadable(&self) -> bool {
        self.lock().entries.unreadable.is_some()
    }

    pub(crate) fn coverage(&self, path: &str) -> Option<Coverage> {
        self.lock().entries.get(path, false)
    }

    /// Claiming an ancestor must also see a private debt with no index row.
    pub(in crate::path_gate) fn check_prefixes(
        &self,
        prefixes: &[String],
    ) -> Result<u64, Coverage> {
        let (version, entries) = self.snapshot();
        if let Some(coverage) = prefixes.iter().find_map(|p| entries.get(p, true)) {
            return Err(coverage);
        }
        Ok(version)
    }

    /// A guard acquired between the two reads is tentative. Drop it here
    /// on a race, before returning to a retry or releasing the path keys.
    pub(in crate::path_gate) fn confirm<T>(&self, version: u64, guard: T) -> Result<T, Busy> {
        if self.version() == version {
            Ok(guard)
        } else {
            Err(Busy)
        }
    }

    /// Install a fresh inventory before either loader. A late result from a
    /// drained generation cannot replace the next fill's coverage.
    pub(crate) fn replace(
        &self,
        generation: u64,
        entries: Vec<(String, Coverage)>,
        unreadable: Option<String>,
    ) -> bool {
        self.replace_with_intents(generation, entries, unreadable, [])
    }

    pub(crate) fn replace_with_intents<'a>(
        &self,
        generation: u64,
        entries: Vec<(String, Coverage)>,
        unreadable: Option<String>,
        intents: impl IntoIterator<Item = &'a MoveIntent>,
    ) -> bool {
        let entries = Arc::new(Entries::new(entries, unreadable, intents));
        let mut state = self.lock();
        if generation < state.generation {
            return false;
        }
        state.generation = generation;
        state.version += 1;
        state.entries = entries;
        true
    }

    /// A pending group leaves the filter only after its entire union is
    /// fenced. Independent held decisions at the same keys remain.
    pub(in crate::path_gate) fn open_group(
        &self,
        generation: u64,
        group: &str,
        owns: impl Fn(&str) -> bool,
    ) -> Result<(), Busy> {
        let (version, entries) = self.snapshot();
        if entries
            .pending
            .iter()
            .any(|(path, id)| id == group && !owns(path))
        {
            return Err(Busy);
        }
        drop(entries);
        let mut state = self.lock();
        if state.generation != generation
            || state.version != version
            || state.entries.unreadable.is_some()
        {
            return Err(Busy);
        }
        Arc::make_mut(&mut state.entries)
            .pending
            .retain(|_, id| id != group);
        state.version += 1;
        Ok(())
    }

    pub(in crate::path_gate) fn hold(
        &self,
        generation: u64,
        paths: &[(String, String)],
    ) -> Result<(), Busy> {
        let mut state = self.lock();
        if state.generation != generation || state.entries.unreadable.is_some() {
            return Err(Busy);
        }
        let entries = Arc::make_mut(&mut state.entries);
        for (path, id) in paths {
            entries
                .held
                .entry(path.clone())
                .or_default()
                .insert(id.clone());
        }
        state.version += 1;
        Ok(())
    }

    pub(in crate::path_gate) fn release_held(
        &self,
        generation: u64,
        intent: &str,
        paths: &[String],
    ) -> Result<Arc<Entries>, Busy> {
        let mut state = self.lock();
        if state.generation != generation
            || state.entries.unreadable.is_some()
            || paths.iter().any(|p| {
                state
                    .entries
                    .held
                    .get(p)
                    .is_none_or(|ids| !ids.contains(intent))
            })
        {
            return Err(Busy);
        }
        let entries = Arc::make_mut(&mut state.entries);
        for path in paths {
            if let Some(ids) = entries.held.get_mut(path) {
                ids.remove(intent);
                if ids.is_empty() {
                    entries.held.remove(path);
                }
            }
        }
        state.version += 1;
        Ok(Arc::clone(&state.entries))
    }

    /// Keep the global block in force while the recovery owner builds a
    /// fresh inventory and loads sessions using this staged view.
    pub(in crate::path_gate) fn begin_repair<'a>(
        self: &Arc<Self>,
        generation: u64,
        entries: Vec<(String, Coverage)>,
        intents: impl IntoIterator<Item = &'a MoveIntent>,
    ) -> Option<RepairPass> {
        let version = {
            let state = self.lock();
            if state.generation != generation || state.entries.unreadable.is_none() {
                return None;
            }
            state.version
        };
        let entries = Entries::new(entries, None, intents);
        if entries.unreadable.is_some() {
            return None;
        }
        Some(RepairPass {
            filter: Arc::clone(self),
            generation,
            version,
            entries: Arc::new(entries),
        })
    }
}

/// Authority for one attempt against one instance of an unreadable store.
/// The version changes even if another fill names the same unreadable file.
pub(in crate::path_gate) struct RepairPass {
    filter: Arc<MoveFilter>,
    pub(in crate::path_gate) generation: u64,
    version: u64,
    entries: Arc<Entries>,
}

impl RepairPass {
    pub(in crate::path_gate) fn coverage(&self, path: &str) -> Option<Coverage> {
        self.entries.get(path, false)
    }

    pub(in crate::path_gate) fn snapshot(
        &self,
        filter: &Arc<MoveFilter>,
    ) -> Result<(u64, Arc<Entries>), Busy> {
        if !Arc::ptr_eq(filter, &self.filter) || self.version != filter.version() {
            return Err(Busy);
        }
        Ok((self.version, Arc::clone(&self.entries)))
    }

    /// The empty-key lease excludes a generation change through commit or
    /// rollback, even when the repaired store contains no pending groups.
    pub(in crate::path_gate) fn finish(mut self, lease: &Lease) -> Result<(), Busy> {
        let gate = &lease.0.gate;
        if !lease.0.keys.is_empty()
            || lease.generation() != self.generation
            || !gate.open_in(self.generation)
            || !Arc::ptr_eq(&gate.filter, &self.filter)
            || self
                .entries
                .pending
                .keys()
                .any(|path| !gate.fences.covers(path))
        {
            return Err(Busy);
        }
        Arc::make_mut(&mut self.entries).pending.clear();
        let mut state = self.filter.lock();
        if state.generation != self.generation || state.version != self.version {
            return Err(Busy);
        }
        state.version += 1;
        state.entries = self.entries;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retiring_one_hold_preserves_the_other_at_a_shared_key() {
        let filter = MoveFilter::default();
        let first = Coverage::Held("first".into());
        let second = Coverage::Held("second".into());
        let entries = vec![
            ("d/x".into(), first.clone()),
            ("d/x".into(), second.clone()),
            ("d/y".into(), first),
        ];
        assert!(filter.replace(4, entries, None));
        let version = filter.version();
        let keys = ["d/x", "d/y"].map(String::from);
        assert!(filter.release_held(3, "first", &keys).is_err());
        assert!(filter.release_held(4, "second", &keys).is_err());
        assert_eq!(filter.version(), version);
        filter.release_held(4, "first", &keys).unwrap();
        assert_ne!(filter.version(), version);
        assert_eq!(filter.coverage("d/y"), None);
        assert_eq!(filter.coverage("d/x"), Some(second));
    }

    #[test]
    fn pending_and_held_cover_component_prefixes_and_rowless_ancestors() {
        let filter = MoveFilter::default();
        let pending = Coverage::Pending("group".into());
        let held = Coverage::Held("intent".into());
        let entries = vec![
            ("d-".into(), held.clone()),
            ("d/x/private".into(), held.clone()),
            ("dir".into(), pending.clone()),
            ("dir/y".into(), held.clone()),
        ];
        assert!(filter.replace(2, entries, None));
        assert_eq!(filter.coverage("dir/y/a"), Some(pending));
        assert_eq!(filter.coverage("direct"), None);
        assert_eq!(filter.coverage("d"), None);
        assert_eq!(filter.check_prefixes(&["d".into()]), Err(held));
        assert!(filter.check_prefixes(&["d/z".into()]).is_ok());
        assert!(!filter.replace(1, Vec::new(), None));
        assert!(filter.replace(2, Vec::new(), Some("bad".into())));
        assert!(filter.unreadable());
        assert_eq!(
            filter.coverage("free"),
            Some(Coverage::Unreadable("bad".into()))
        );
    }
}

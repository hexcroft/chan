//! Prefixes whose durable move decision still owns the path. The filter is
//! independent of the tree lock so a refill can keep the gate closed while
//! ordinary recovery inspects unrelated paths.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chan_workspace::{MoveIntent, PartKind};

use crate::path_gate::{Busy, Refused};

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
    held: BTreeMap<String, String>,
    unreadable: Option<String>,
    // A history between names in moves-tmp is absent from the ordinary scan.
    pub(in crate::path_gate) charges: BTreeMap<(String, String), u64>,
}

impl Entries {
    fn new(entries: Vec<(String, Coverage)>, unreadable: Option<String>) -> Self {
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
                    result.held.insert(prefix, intent);
                }
                Coverage::Unreadable(file) => result.unreadable = Some(file),
            }
        }
        result
    }

    pub(in crate::path_gate) fn get(&self, path: &str, overlap: bool) -> Option<Coverage> {
        if let Some(file) = &self.unreadable {
            return Some(Coverage::Unreadable(file.clone()));
        }
        let lookup = |map: &BTreeMap<String, String>| {
            ancestors(path)
                .find_map(|p| map.get(p))
                .or_else(|| if overlap { descendant(map, path) } else { None })
                .cloned()
        };
        lookup(&self.pending)
            .map(Coverage::Pending)
            .or_else(|| lookup(&self.held).map(Coverage::Held))
    }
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
        let mut entries = Entries::new(entries, unreadable);
        for intent in intents {
            for (source, target, part, bytes) in intent.history_charges() {
                if entries.get(source, false).is_some() || entries.get(target, false).is_some() {
                    let charge = entries
                        .charges
                        .entry((source.to_owned(), target.to_owned()))
                        .or_default();
                    if part == PartKind::Tail {
                        *charge = (*charge).max(bytes);
                    }
                }
            }
        }
        let entries = Arc::new(entries);
        let mut state = self.lock();
        if generation < state.generation {
            return false;
        }
        state.generation = generation;
        state.version += 1;
        state.entries = entries;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

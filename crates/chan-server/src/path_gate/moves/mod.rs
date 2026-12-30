//! Move evidence belongs to the tenant generation that loaded it. Consult
//! coverage before looking up any editor, history or file at an endpoint.

use std::sync::Arc;

use chan_workspace::{HeldPhase, Observed, Workspace, WorkspacePath};

use super::PathGate;
use filter::Coverage;

pub(in crate::path_gate) mod boards;
pub(in crate::path_gate) mod filter;
pub(in crate::path_gate) mod recovery;
mod table;
pub(in crate::path_gate) mod transaction;

pub(in crate::path_gate) use table::{Carried, MoveTable};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::path_gate) enum Presence {
    Regular,
    NonRegular,
    Absent,
    Uncertain,
}

/// A removed file can only be judged absent while its registered root
/// still answers. An open directory handle outlives a detached root.
pub(in crate::path_gate) async fn path_presence(
    workspace: &Arc<Workspace>,
    path: &str,
) -> Presence {
    #[cfg(test)]
    let fault = presence_fault::take(workspace, path);
    let (workspace, path) = (workspace.clone(), path.to_owned());
    let look = move || {
        let stands = |_again: bool| {
            #[cfg(test)]
            if fault
                == Some(if _again {
                    presence_fault::Fault::Recheck
                } else {
                    presence_fault::Fault::Root
                })
            {
                return false;
            }
            Observed::root_stands(&workspace).is_ok()
        };
        let classify = || {
            #[cfg(test)]
            if fault == Some(presence_fault::Fault::Classify) {
                return Err(chan_workspace::ChanError::Io(
                    "classification failed".into(),
                ));
            }
            workspace.classify_workspace_path(&path)
        };
        if !stands(false) {
            return Presence::Uncertain;
        }
        match classify() {
            Ok(WorkspacePath::Regular(_)) => Presence::Regular,
            Ok(WorkspacePath::Directory(_) | WorkspacePath::Special(_)) => Presence::NonRegular,
            Ok(WorkspacePath::Missing) if stands(true) => Presence::Absent,
            _ => Presence::Uncertain,
        }
    };
    #[cfg(test)]
    let job = if fault == Some(presence_fault::Fault::Cancelled) {
        let job = tokio::spawn(std::future::pending());
        job.abort();
        job
    } else {
        tokio::task::spawn_blocking(look)
    };
    #[cfg(not(test))]
    let job = tokio::task::spawn_blocking(look);
    job.await.unwrap_or(Presence::Uncertain)
}

#[cfg(test)]
pub(in crate::path_gate) mod presence_fault {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::{Mutex, PoisonError};

    use super::Workspace;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum Fault {
        Classify,
        Root,
        Recheck,
        Cancelled,
    }

    static NEXT: Mutex<BTreeMap<(PathBuf, String), Fault>> = Mutex::new(BTreeMap::new());

    pub fn inject(workspace: &Workspace, path: &str, fault: Fault) {
        let old = NEXT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((workspace.root().to_owned(), path.to_owned()), fault);
        assert_eq!(old, None, "the preceding look never ran");
    }

    pub(super) fn take(workspace: &Workspace, path: &str) -> Option<Fault> {
        NEXT.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(workspace.root().to_owned(), path.to_owned()))
    }

    pub fn assert_consumed(workspace: &Workspace, path: &str) {
        assert_eq!(take(workspace, path), None, "the look never ran");
    }
}

/// Replay precedes the history inventory. In particular, a readable record
/// alone cannot be used as a redirect until its storage barriers stand.
pub(in crate::path_gate) async fn load(
    gate: &PathGate,
    workspace: &Arc<Workspace>,
    generation: u64,
) -> bool {
    let ws = workspace.clone();
    let result = tokio::task::spawn_blocking(move || ws.replay_moves()).await;
    if gate.generation() != generation {
        return false;
    }
    let Ok(Ok(replay)) = result else {
        gate.filter
            .replace(generation, Vec::new(), Some("moves".into()));
        return false;
    };
    if let Some(file) = replay.unreadable.first() {
        gate.filter
            .replace(generation, Vec::new(), Some(file.clone()));
        return false;
    }
    let mut coverage = Vec::new();
    for held in &replay.held {
        let group = Coverage::Held(held.intent_id().to_owned());
        for path in held
            .paths()
            .iter()
            .filter(|path| path.phase != HeldPhase::Released)
        {
            coverage.push((path.path.clone(), group.clone()));
            coverage.push((path.new_path.clone(), group.clone()));
        }
        for debt in held.debts() {
            coverage.push((debt.path().to_owned(), group.clone()));
        }
    }
    for pending in &replay.pending {
        let group = Coverage::Pending(pending.intent_id().to_owned());
        coverage.push((pending.src().to_owned(), group.clone()));
        coverage.push((pending.dst().to_owned(), group.clone()));
        if let Some(path) = pending.private_name() {
            coverage.push((path.to_owned(), group));
        }
    }
    for published in &replay.resumed {
        let intent = published.intent();
        let group = Coverage::Pending(intent.intent_id().to_owned());
        coverage.push((intent.src().to_owned(), group.clone()));
        coverage.push((intent.dst().to_owned(), group));
    }
    gate.moves.replace(&replay.completed);
    let intents = replay
        .held
        .iter()
        .map(|held| held.open())
        .chain(replay.resumed.iter().map(|published| published.intent()));
    gate.filter
        .replace_with_intents(generation, coverage, None, intents)
}

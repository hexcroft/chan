//! Move evidence belongs to the tenant generation that loaded it. Consult
//! coverage before looking up any editor, history or file at an endpoint.

use std::sync::Arc;

use chan_workspace::{HeldPhase, Observed, Workspace, WorkspacePath};

use super::PathGate;
use filter::Coverage;

pub(in crate::path_gate) mod boards;
pub(in crate::path_gate) mod filter;
mod table;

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
    let (workspace, path) = (workspace.clone(), path.to_owned());
    tokio::task::spawn_blocking(move || {
        if Observed::root_stands(&workspace).is_err() {
            return Presence::Uncertain;
        }
        match workspace.classify_workspace_path(&path) {
            Ok(WorkspacePath::Regular(_)) => Presence::Regular,
            Ok(WorkspacePath::Directory(_) | WorkspacePath::Special(_)) => Presence::NonRegular,
            Ok(WorkspacePath::Missing) if Observed::root_stands(&workspace).is_ok() => {
                Presence::Absent
            }
            _ => Presence::Uncertain,
        }
    })
    .await
    .unwrap_or(Presence::Uncertain)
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

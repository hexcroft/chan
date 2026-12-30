//! Move evidence belongs to the tenant generation that loaded it. Consult
//! coverage before looking up any editor, history or file at an endpoint.

use std::sync::Arc;

use chan_workspace::{Observed, Workspace, WorkspacePath};

pub(in crate::path_gate) use recovery::load;
mod held;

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

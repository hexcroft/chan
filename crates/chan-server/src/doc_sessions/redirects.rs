//! A redirect never locks its second path. Read each owner separately,
//! starting the version bracket before the first hop, then retry from the
//! original name if any ownership changed during the traversal.
use super::*;
use crate::path_gate::moves::filter::Coverage;
use std::ops::{Deref, DerefMut};

pub(super) struct Sessions<'a> {
    map: std::sync::MutexGuard<'a, HashMap<String, Arc<DocSession>>>,
    version: &'a AtomicU64,
}

impl<'a> Sessions<'a> {
    pub(super) fn lock(registry: &'a DocRegistry) -> Self {
        Self {
            map: registry.sessions.lock().unwrap_or_else(|e| e.into_inner()),
            version: &registry.registry_version,
        }
    }
}

impl Deref for Sessions<'_> {
    type Target = HashMap<String, Arc<DocSession>>;
    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

impl DerefMut for Sessions<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.version.fetch_add(1, Ordering::Release);
        &mut self.map
    }
}

impl DocRegistry {
    pub(in crate::path_gate) fn registry_version(&self) -> u64 {
        self.registry_version.load(Ordering::Acquire)
    }

    fn versions(&self) -> [u64; 5] {
        [
            self.gate.moves.version(),
            self.gate.filter.version(),
            self.gate.fences().version(),
            self.histories.version(),
            self.registry_version(),
        ]
    }

    fn lookup(&self, path: &str, epoch: &str) -> Result<(), AttachError> {
        let index = |path: &str| {
            self.histories
                .selected_epoch(path)
                .map_err(|_| AttachError::Busy)
        };
        if self
            .get(path)
            .is_some_and(|session| session.lock_state().image.id == epoch)
            || index(path)?.as_deref() == Some(epoch)
        {
            return Ok(());
        }
        let Some((to, intent_id)) = self
            .gate
            .moves
            .follow(path, epoch)
            .map_err(|_| AttachError::MoveUnverified)?
        else {
            return Ok(());
        };
        #[cfg(test)]
        if let Some(after_hop) = self.attach_probe.after_hop.lock().unwrap().as_mut() {
            after_hop();
        }
        match self.gate.filter.coverage(&to) {
            Some(Coverage::Held(_)) => return Err(AttachError::MoveUnverified),
            Some(_) => return Err(AttachError::Busy),
            None => {}
        }
        if self.gate.fences().covers(&to) {
            return Err(AttachError::Busy);
        }
        let selected = index(&to)?;
        let matches = match self.get(&to) {
            Some(session) => session.lock_state().image.id == epoch,
            None => selected.as_deref() == Some(epoch),
        };
        if !matches || path == to {
            return Err(AttachError::MoveUnverified);
        }
        Err(AttachError::Moved {
            from: path.into(),
            to,
            epoch: epoch.into(),
            intent_id,
        })
    }

    pub(super) fn redirect(&self, path: &str, epoch: &str) -> Result<(), AttachError> {
        for _ in 0..2 {
            let before = self.versions();
            let result = self.lookup(path, epoch);
            if before == self.versions() {
                return result;
            }
        }
        Err(AttachError::Busy)
    }
}

#[cfg(test)]
pub(in crate::path_gate) mod probes {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(in crate::path_gate) enum At {
        First,
        Second,
        Rotate,
    }

    #[derive(Clone, Copy, Debug)]
    pub(in crate::path_gate) enum Change {
        Freeze,
        Mark,
        Unsettle,
    }

    #[derive(Default)]
    pub(in crate::path_gate) struct Probe {
        pub(in crate::path_gate) change: Mutex<Option<(At, Change)>>,
        pub(in crate::path_gate) rotations: AtomicUsize,
        pub(in crate::path_gate) decodes: AtomicUsize,
        pub(in crate::path_gate) before_settle: Mutex<Option<RecordGate>>,
        pub(in crate::path_gate) after_hop: Mutex<Option<Box<dyn FnMut() + Send>>>,
    }

    impl Probe {
        pub(in crate::path_gate::doc_sessions) fn apply(
            &self,
            registry: &DocRegistry,
            session: &DocSession,
            slot: Option<&mut SlotHeld>,
            at: At,
        ) -> Option<FreezeHold> {
            if at == At::Rotate {
                self.rotations.fetch_add(1, Ordering::SeqCst);
            }
            let (_, change) = self
                .change
                .lock()
                .unwrap()
                .take_if(|(when, _)| *when == at)?;
            match change {
                Change::Freeze => return Some(registry.freeze()),
                Change::Mark => {
                    session.lock_state().move_state = Some(MoveState::Marked {
                        owner: 7,
                        version: 0,
                        left: SessionState::Removed,
                    });
                }
                Change::Unsettle => slot.unwrap().slot.lineage_unsettled = true,
            }
            None
        }

        pub(in crate::path_gate::doc_sessions) async fn wait_before_settle(&self) {
            let gate = self.before_settle.lock().unwrap().take();
            if let Some(gate) = gate {
                let _ = gate.entered.send(());
                let _ = gate.release.await;
            }
        }
    }
}

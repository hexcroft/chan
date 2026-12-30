//! Board identity lives for a gate generation. All operations run under
//! the scene map lock so a reaper cannot race registration or detach.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use crate::path_gate::scene_sessions::{AttachError, SceneSession};

const GRACE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
pub(in crate::path_gate) struct Board<'a> {
    pub client: &'a str,
    pub resume: bool,
}

enum State {
    Live(u64),
    Detached(Instant),
}

struct Binding {
    session: Arc<SceneSession>,
    state: State,
}

#[derive(Default)]
pub(in crate::path_gate) struct Bindings {
    entries: HashMap<(u64, String), Binding>,
}

impl Bindings {
    pub(in crate::path_gate) fn expire(&mut self) {
        let now = Instant::now();
        self.entries
            .retain(|_, binding| !matches!(binding.state, State::Detached(until) if now >= until));
    }

    pub(in crate::path_gate) fn pins(&self, session: &Arc<SceneSession>) -> bool {
        self.entries
            .values()
            .any(|b| Arc::ptr_eq(&b.session, session))
    }

    pub(in crate::path_gate) fn forget(&mut self, session: &Arc<SceneSession>) {
        self.entries
            .retain(|_, b| !Arc::ptr_eq(&b.session, session));
    }

    pub(in crate::path_gate) fn check(
        &mut self,
        generation: u64,
        board: Board<'_>,
    ) -> Result<(), AttachError> {
        self.expire();
        if !board.resume
            && self
                .entries
                .contains_key(&(generation, board.client.to_owned()))
        {
            return Err(AttachError::ClientInUse);
        }
        Ok(())
    }

    pub(in crate::path_gate) fn bind(
        &mut self,
        generation: u64,
        board: Board<'_>,
        session: &Arc<SceneSession>,
        attach_id: u64,
    ) -> Result<(), AttachError> {
        // A dial at another path may have bound this id during the read.
        self.check(generation, board)?;
        self.entries.insert(
            (generation, board.client.to_owned()),
            Binding {
                session: Arc::clone(session),
                state: State::Live(attach_id),
            },
        );
        Ok(())
    }

    pub(in crate::path_gate) fn detach(&mut self, generation: u64, client: &str, attach_id: u64) {
        if let Some(binding) = self.entries.get_mut(&(generation, client.to_owned())) {
            if matches!(binding.state, State::Live(owner) if owner == attach_id) {
                binding.state = State::Detached(Instant::now() + GRACE);
            }
        }
    }
}

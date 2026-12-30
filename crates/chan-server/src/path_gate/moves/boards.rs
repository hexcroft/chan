//! Board identity lives for a gate generation. All operations run under
//! the scene map lock so a reaper cannot race registration or detach.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chan_workspace::{Landed, Relation};
use tokio::time::Instant;

use crate::path_gate::scene_sessions::{AttachError, SceneSession};

const GRACE: Duration = Duration::from_secs(60);
const HISTORY: usize = 8;

#[derive(Clone, Copy)]
pub(in crate::path_gate) struct Board<'a> {
    pub client: &'a str,
    pub resume: bool,
}

#[derive(Clone, PartialEq, Eq)]
enum State {
    Live(u64),
    Detached(Instant),
    Handoff(String),
}

#[derive(Clone, PartialEq, Eq)]
enum Witness {
    Verified(Landed),
    // Keep the last sealed image for a subsequent move. It can never
    // authorize a dial or write, even if the old image reappears.
    Unverified(Landed),
}

impl Witness {
    fn image(&self) -> &Landed {
        match self {
            Self::Verified(image) | Self::Unverified(image) => image,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Carried {
    intent: String,
    from: Vec<String>,
    witness: Witness,
}

#[derive(Clone)]
pub(in crate::path_gate) struct Binding {
    pub session: Arc<SceneSession>,
    state: State,
    carried: Option<Carried>,
}

impl Binding {
    pub(in crate::path_gate) fn target(&self, from: &str) -> Result<(&str, &Landed), AttachError> {
        let carried = self.carried.as_ref().ok_or(AttachError::Busy)?;
        if self.session.path != from && !carried.from.iter().any(|p| p == from) {
            return Err(AttachError::MoveUnverified);
        }
        match &carried.witness {
            Witness::Verified(image) => Ok((&carried.intent, image)),
            Witness::Unverified(_) => Err(AttachError::MoveUnverified),
        }
    }
}

type Key = (u64, String);

/// Held by the move owner until all its staged sessions stand in the map.
/// The original paths and evidence also cover a partial insertion unwind.
pub(in crate::path_gate) struct Handoff(Vec<(Key, Option<Carried>)>);

#[derive(Default)]
pub(in crate::path_gate) struct Bindings {
    entries: HashMap<Key, Binding>,
    // A held move can still be probed through an earlier name. Keep the
    // intent and source until retirement, without pinning the dead session.
    held: HashMap<Key, (String, String)>,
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

    pub(in crate::path_gate) fn sample(
        &mut self,
        generation: u64,
        board: Board<'_>,
    ) -> Result<Option<Binding>, AttachError> {
        self.expire();
        let key = (generation, board.client.to_owned());
        if self.held.contains_key(&key) {
            return Err(if board.resume {
                AttachError::MoveUnverified
            } else {
                AttachError::ClientInUse
            });
        }
        let Some(binding) = self.entries.get(&key) else {
            return Ok(None);
        };
        if !board.resume {
            return Err(AttachError::ClientInUse);
        }
        if matches!(binding.state, State::Handoff(_)) {
            return Err(AttachError::Busy);
        }
        Ok(binding.carried.as_ref().map(|_| binding.clone()))
    }

    pub(in crate::path_gate) fn unchanged(
        &mut self,
        generation: u64,
        board: Board<'_>,
        prior: &Binding,
    ) -> bool {
        self.expire();
        self.entries
            .get(&(generation, board.client.to_owned()))
            .is_some_and(|b| {
                Arc::ptr_eq(&b.session, &prior.session)
                    && b.state == prior.state
                    && b.carried == prior.carried
            })
    }

    pub(in crate::path_gate) fn bind(
        &mut self,
        generation: u64,
        board: Board<'_>,
        session: &Arc<SceneSession>,
        attach_id: u64,
        proved: Option<&Binding>,
    ) -> Result<(), AttachError> {
        // Another dial or a handoff can take this id during the read.
        let carried = if let Some(prior) = proved {
            if !Arc::ptr_eq(&prior.session, session) || !self.unchanged(generation, board, prior) {
                return Err(AttachError::Busy);
            }
            prior.carried.clone()
        } else {
            if self.sample(generation, board)?.is_some() {
                return Err(AttachError::Busy);
            }
            None
        };
        self.entries.insert(
            (generation, board.client.to_owned()),
            Binding {
                session: Arc::clone(session),
                state: State::Live(attach_id),
                carried,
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

    pub(in crate::path_gate) fn claim(
        &mut self,
        session: &Arc<SceneSession>,
        intent: &str,
    ) -> Handoff {
        self.expire();
        let mut prior = Vec::new();
        for (key, binding) in &mut self.entries {
            if Arc::ptr_eq(&binding.session, session) {
                binding.state = State::Handoff(intent.to_owned());
                prior.push((key.clone(), binding.carried.clone()));
            }
        }
        Handoff(prior)
    }

    pub(in crate::path_gate) fn advance(
        &mut self,
        handoff: &Handoff,
        source: &str,
        staged: &Arc<SceneSession>,
        image: &Landed,
        relation: Relation,
    ) {
        for (key, prior) in &handoff.0 {
            let Some(binding) = self.entries.get_mut(key) else {
                continue;
            };
            let State::Handoff(intent) = &binding.state else {
                continue;
            };
            let mut from = prior.as_ref().map(|p| p.from.clone()).unwrap_or_default();
            from.retain(|path| path != &staged.path && path != source);
            if staged.path != source {
                from.insert(0, source.to_owned());
                from.truncate(HISTORY);
            }
            let failed = prior
                .as_ref()
                .is_some_and(|p| matches!(p.witness, Witness::Unverified(_)));
            let witness = if failed || relation == Relation::Contradicted {
                Witness::Unverified(image.clone())
            } else {
                Witness::Verified(image.clone())
            };
            binding.session = Arc::clone(staged);
            binding.carried = Some(Carried {
                intent: intent.clone(),
                from,
                witness,
            });
        }
    }

    pub(in crate::path_gate) fn restore(&mut self, handoff: &Handoff, session: &Arc<SceneSession>) {
        for (key, prior) in &handoff.0 {
            if let Some(binding) = self.entries.get_mut(key) {
                if matches!(binding.state, State::Handoff(_)) {
                    binding.session = Arc::clone(session);
                    binding.carried.clone_from(prior);
                }
            }
        }
    }

    pub(in crate::path_gate) fn hold(&mut self, intent: &str) {
        self.entries.retain(|key, binding| {
            if matches!(&binding.state, State::Handoff(id) if id == intent) {
                self.held.insert(
                    key.clone(),
                    (intent.to_owned(), binding.session.path.clone()),
                );
                return false;
            }
            true
        });
    }

    pub(in crate::path_gate) fn release_held(
        &mut self,
        intent: &str,
        paths: &[String],
        done: bool,
    ) {
        self.held
            .retain(|_, (id, path)| id != intent || (!done && !paths.contains(path)));
    }

    pub(in crate::path_gate) fn release(&mut self, intent: &str) {
        let until = Instant::now() + GRACE;
        for binding in self.entries.values_mut() {
            if matches!(&binding.state, State::Handoff(id) if id == intent) {
                binding.state = State::Detached(until);
            }
        }
    }

    /// Every client carried with this session must vouch for the same bytes.
    /// Keep even failed provenance available to the next seal.
    pub(in crate::path_gate) fn witness(
        &mut self,
        session: &Arc<SceneSession>,
    ) -> Option<(Landed, bool)> {
        self.expire();
        let mut witnesses = self
            .entries
            .values()
            .filter(|b| Arc::ptr_eq(&b.session, session))
            .filter_map(|b| b.carried.as_ref().map(|c| &c.witness));
        let first = witnesses.next()?;
        let verified = matches!(first, Witness::Verified(_)) && witnesses.all(|w| w == first);
        Some((first.image().clone(), verified))
    }

    pub(in crate::path_gate) fn renew(
        &mut self,
        session: &Arc<SceneSession>,
        next: Option<Landed>,
    ) {
        for binding in self
            .entries
            .values_mut()
            .filter(|b| Arc::ptr_eq(&b.session, session))
        {
            if let Some(carried) = &mut binding.carried {
                if let Witness::Verified(previous) = &carried.witness {
                    carried.witness = match &next {
                        Some(image) => Witness::Verified(image.clone()),
                        None => Witness::Unverified(previous.clone()),
                    };
                }
            }
        }
    }
}

//! A move keeps its live authority separate from the record it moves.
//! The pair can lag a journal and knows neither a verbatim baseline nor
//! the pending observation of an open editor.

mod held;
mod manifest;
mod reaped;
mod recover;
#[cfg(test)]
mod tests;

use super::*;
use crate::path_gate::session::doc::moved_frame;
use chan_workspace::{Relation, SourceState};
pub(super) use reaped::Reaped;

fn refused(path: &str, reason: &str) -> ChanError {
    ChanError::Io(format!("moving the editor state of {path}: {reason}"))
}

/// A detached capture, with neither a path pin nor a writable journal
/// handle. The move can rebuild it on either side of the rename.
#[derive(Clone)]
pub(in crate::path_gate) struct DocCarry {
    path: String,
    new_path: String,
    text: String,
    budget: WriteBudget,
    baseline: DurableBaseline,
    flushed_mtime_ns: Option<i64>,
    flushed_size: Option<u64>,
    state: SessionState,
    protected: bool,
    held: bool,
    history: lineage::History,
    recorded: Option<Recorded>,
    journal: bool,
}

impl DocCarry {
    pub(in crate::path_gate) fn path(&self) -> &str {
        &self.path
    }

    pub(in crate::path_gate) fn new_path(&self) -> &str {
        &self.new_path
    }

    fn source_state(&self) -> SourceState {
        if matches!(self.state, SessionState::Conflicted(_)) {
            SourceState::Conflicted
        } else if self.state.is_dirty() {
            SourceState::Dirty
        } else {
            SourceState::Clean
        }
    }
}

impl DocSession {
    pub(super) fn has_history_pin(&self) -> bool {
        self.history_pin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
}

impl DocRegistry {
    /// Settle earlier publications and repair the selector. There is no
    /// flush of the current edits. The slot still excludes a prepared
    /// push when the reversible flag becomes a mark.
    pub(in crate::path_gate) async fn capture_move(
        &self,
        leaving: &Leaving,
        dest: &str,
        workspace: &Arc<Workspace>,
        writes: &SelfWrites,
        held: &Lease,
    ) -> Result<Option<DocCarry>, ChanError> {
        let session = &leaving.session;
        let path = leaving.path();
        let io = session.lock_io(self.covering(held, path)?).await;
        if !self.get(path).is_some_and(|s| Arc::ptr_eq(&s, session)) {
            return Err(refused(path, "the prepared editor changed"));
        }
        if session.is_removed() {
            return Ok(None);
        }
        let (settled, io) = settle_first(session, workspace, writes, io).await;
        if settled.stands()
            || !matches!(
                session.settle_owed_removal(workspace, &io).await,
                OwedRemoval::NotOwed | OwedRemoval::Removed
            )
        {
            return Err(refused(path, "a prior publication is unsettled"));
        }
        let mut slot = session.hold_slot().await;
        slot._cover = Some(io.cover());
        let (slot, result) = session
            .step_and_clean(slot, workspace, Recording::Owed)
            .await;
        result.map_err(ChanError::Io)?;
        let mut slot = slot.ok_or_else(|| refused(path, "the record step was interrupted"))?;

        // A clean session may have no selector yet. After a crash its
        // epoch must be selected by the very bytes this move carries.
        let selected = self
            .histories
            .selected_epoch(path)
            .map_err(|_| refused(path, "the history inventory is incomplete"))?;
        let clean = {
            let st = session.lock_state();
            (continuity::clean(&st.session_state) && selected.as_ref() != Some(&st.image.id))
                .then(|| st.history())
        };
        if let Some(history) = clean {
            let (returned, end) = session
                .run_selection(slot, workspace, Plan::Remove, Some(history))
                .await;
            end.result().map_err(ChanError::Io)?;
            slot = returned.ok_or_else(|| refused(path, "the selector was not proved"))?;
        }

        let mut st = session.lock_state();
        if session.closed.load(Ordering::SeqCst)
            || !matches!(st.move_state, Some(MoveState::Flagged { owner }) if owner == leaving.owner)
            || slot.slot.owes(&st)
            || slot.slot.intent.is_some()
            || slot.slot.look_owed
        {
            return Err(refused(path, "the capture is unsettled"));
        }
        if matches!(st.session_state, SessionState::Removed) {
            return Ok(None);
        }
        let recorded = match &slot.slot.holds {
            Holds::Recorded(record) => Some(record.clone()),
            Holds::Absent => None,
            Holds::Unsettled => return Err(refused(path, "the pair is unsettled")),
        };
        let carry = DocCarry {
            path: path.to_owned(),
            new_path: dest.to_owned(),
            text: st.text.clone(),
            budget: st.write_budget.clone(),
            baseline: st.baseline.clone(),
            flushed_mtime_ns: st.flushed_mtime_ns,
            flushed_size: st.flushed_size,
            state: st.session_state.clone(),
            protected: st.protected(),
            held: st.continuity_held,
            history: st.history(),
            recorded,
            journal: !matches!(slot.slot.journal, SlotJournal::None { .. }),
        };
        // This is a reversible mark. It must not clear protection of a
        // conflict or incur a record step for the temporary removed state.
        let left = std::mem::replace(&mut st.session_state, SessionState::Removed);
        st.move_state = Some(MoveState::Marked {
            owner: leaving.owner,
            left,
            version: st.image.version,
        });
        Ok(Some(carry))
    }

    /// Once Open is durable, end each stream after everything already
    /// acknowledged. Delayed handles retain only a closed editor.
    pub(in crate::path_gate) async fn end_move(
        &self,
        leaving: Leaving,
        dest: &str,
        intent: &str,
        held: &Lease,
    ) -> Result<(), ChanError> {
        let path = leaving.path();
        let session = &leaving.session;
        let io = session.lock_io(self.covering(held, path)?).await;
        let mut slot = session.record_slot.lock().await;
        if !self.get(path).is_some_and(|s| Arc::ptr_eq(&s, session)) {
            return Err(refused(path, "the captured editor changed"));
        }
        {
            let mut st = session.lock_state();
            if !matches!(st.move_state, Some(MoveState::Marked { owner, version, .. })
                if owner == leaving.owner && version == st.image.version)
                || slot.unsettled()
                || slot.intent.is_some()
                || slot.look_owed
            {
                return Err(refused(path, "the seal no longer names this editor"));
            }
            let frame = moved_frame(
                path.to_owned(),
                dest.to_owned(),
                st.image.id.clone(),
                intent.to_owned(),
                false,
            );
            session.closed.store(true, Ordering::SeqCst);
            st.move_state = None;
            for (_, sink) in st.attaches.drain() {
                if sink.client.is_some() {
                    sink.outbox.end(frame.clone(), 1000, "moved");
                } else {
                    sink.outbox.terminal.end("moved");
                }
            }
            session.attach_count.store(0, Ordering::Relaxed);
            st.cursors.clear();
        }
        *slot = RecordSlot::absent();
        drop(slot);
        drop(io);
        self.remove_moved(session)?;
        let pin = session
            .history_pin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        drop(pin);
        Ok(())
    }

    fn remove_moved(&self, session: &Arc<DocSession>) -> Result<(), ChanError> {
        let mut sessions = self.lock_sessions();
        if !sessions
            .get(&session.path)
            .is_some_and(|s| Arc::ptr_eq(s, session))
        {
            return Err(refused(&session.path, "the editor was replaced"));
        }
        sessions.remove(&session.path);
        Ok(())
    }

    /// Reconstruct under the move's claim, without touching the file or
    /// the pair. A proved abort uses the same capture at its source.
    pub(in crate::path_gate) fn stage_doc(
        &self,
        carry: &DocCarry,
        landed: Option<Relation>,
        claim: &Claim,
    ) -> Result<Arc<DocSession>, ChanError> {
        let path = if landed.is_some() {
            carry.new_path()
        } else {
            carry.path()
        };
        let disk_hash = match &carry.state {
            SessionState::Conflicted(conflict) => conflict.disk_version,
            _ => carry.baseline.content_hash,
        };
        let mut session = DocSession::recovered(
            path,
            carry.text.clone(),
            carry.history.image.version,
            carry.budget.budget(),
            carry.state.clone(),
            carry.baseline.clone(),
            disk_hash,
            carry.flushed_mtime_ns,
            carry.flushed_size,
        );
        let st = session.state.get_mut().unwrap_or_else(|e| e.into_inner());
        st.write_budget = carry.budget.clone();
        st.image = carry.history.image.clone();
        st.tail = carry.history.tail.clone();
        st.protected = carry.protected;
        st.continuity_held =
            landed.map_or(carry.held, |relation| relation == Relation::Contradicted);
        if let Some(recorded) = &carry.recorded {
            let slot = RecordSlot {
                holds: Holds::Recorded(recorded.clone()),
                recorded_version: Some(st.image.version),
                journal: if carry.journal {
                    SlotJournal::Foreign
                } else {
                    SlotJournal::None { owed: false }
                },
                ..RecordSlot::absent()
            };
            session.set_record_slot(slot);
        }
        self.stage(session, claim)
    }

    fn stage(&self, mut session: DocSession, claim: &Claim) -> Result<Arc<DocSession>, ChanError> {
        let pin = claim
            .owner_pin(&session.path)
            .ok_or_else(|| refused(&session.path, "history pin unavailable"))?;
        session.history_pin = Mutex::new(Some(pin));
        session.histories = self.histories.clone();
        session
            .detached_at
            .store(now_unix_millis(), Ordering::Relaxed);
        let st = session.state.get_mut().unwrap_or_else(|e| e.into_inner());
        st.flush_now = st.session_state.is_dirty();
        st.fold_owed = true;
        Ok(Arc::new(session))
    }

    /// Commit a private editor after Done. The claim excludes a fresh
    /// attachment between the removed-state check and the map change.
    pub(in crate::path_gate) fn register_doc(
        &self,
        staged: &Arc<DocSession>,
    ) -> Result<(), ChanError> {
        let prior = self.lock_sessions().get(&staged.path).cloned();
        if let Some(session) = &prior {
            if Arc::ptr_eq(session, staged) {
                return Ok(());
            }
            if !session.is_removed() {
                return Err(refused(&staged.path, "another editor is live"));
            }
        }
        let mut sessions = self.lock_sessions();
        match (sessions.get(&staged.path), prior.as_ref()) {
            (None, None) => {}
            (Some(session), Some(previous)) if Arc::ptr_eq(session, previous) => {}
            _ => return Err(refused(&staged.path, "the destination editor changed")),
        }
        sessions.insert(staged.path.clone(), Arc::clone(staged));
        Ok(())
    }

    pub(in crate::path_gate) fn unwind_doc(&self, staged: &Arc<DocSession>) {
        let _ = self.remove_moved(staged);
    }

    pub(in crate::path_gate) fn wake_docs(&self) {
        self.flush_wake.notify_one();
    }
}

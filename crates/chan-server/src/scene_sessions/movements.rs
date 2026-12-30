//! A scene stays live and push-excluded until its source is sealed. The
//! move owner keeps the old session until all its private successors can
//! be registered together. Neither a dial nor a flush can establish a
//! board relationship by reading the destination alone.

use super::*;
use crate::path_gate::moves::boards::Handoff;
use crate::path_gate::moves::filter::{Coverage, RepairPass};
use chan_workspace::{
    Landed, MoveSource, Observed, Proof, Published, Relation, SourceKind, SourceState, Unobserved,
    WriteFailure,
};
use sha2::{Digest, Sha256};
use std::sync::{PoisonError, Weak};

#[derive(Clone)]
pub(super) struct Origin {
    // Avoid a registry -> session -> registry cycle. The bindings themselves
    // hold strong pointers. Losing the map cannot authorize a write.
    map: Weak<Mutex<SceneMap>>,
    landed: Landed,
    relation: Relation,
}

pub(in crate::path_gate) struct SceneCarry {
    leaving: Leaving,
    destination: String,
    map: Weak<Mutex<SceneMap>>,
    handoff: Handoff,
}

fn failed(error: impl ToString) -> ChanError {
    ChanError::Io(error.to_string())
}

fn moved(from: &str, to: &str, client: &str, intent: &str, done: bool) -> String {
    serialize(&ServerFrame::Moved {
        from: from.to_owned(),
        to: to.to_owned(),
        client: client.to_owned(),
        intent_id: intent.to_owned(),
        done,
    })
}

impl SceneCarry {
    pub(in crate::path_gate) fn path(&self) -> &str {
        self.leaving.path()
    }

    pub(in crate::path_gate) fn destination(&self) -> &str {
        &self.destination
    }

    pub(in crate::path_gate) fn stage(
        &self,
        landed: &Landed,
        relation: Relation,
    ) -> Arc<SceneSession> {
        self.rebuild(
            self.destination(),
            Some(Origin {
                map: self.map.clone(),
                landed: landed.clone(),
                relation,
            }),
        )
    }

    fn rebuild(&self, path: &str, movement: Option<Origin>) -> Arc<SceneSession> {
        let st = self.leaving.session.lock_state();
        let Some(MoveState::Marked { left, .. }) = &st.move_state else {
            unreachable!("only an ended, marked drawing is carried")
        };
        // Observations in progress were made at the old name. Preserve the
        // dirty clock and conflict inputs, and corroborate afresh here.
        let state = match left {
            SessionState::Conflicted(c) => SessionState::Conflicted(SessionConflict {
                id: c.id.clone(),
                baseline_version: c.baseline_version,
                disk_version: c.disk_version,
                authority_version: c.authority_version,
                disk_mtime_ns: c.disk_mtime_ns,
                pending: None,
            }),
            _ => left
                .dirty_since()
                .map_or(SessionState::Clean, |since| SessionState::Dirty { since }),
        };
        let baseline = DurableBaseline {
            content: st.baseline.content.clone(),
            content_hash: st.baseline.content_hash,
            mtime_ns: st.baseline.mtime_ns,
            authority_version: st.baseline.authority_version,
            verbatim: st.baseline.verbatim,
        };
        let mut session = SceneSession::recovered(
            path,
            st.scene.clone(),
            st.version,
            st.write_budget,
            state,
            baseline,
            st.baseline.content_hash,
            st.flushed_mtime_ns,
            st.flushed_size,
        );
        session.movement = movement;
        session
            .detached_at
            .store(now_unix_millis(), Ordering::Relaxed);
        {
            let mut new = session.lock_state();
            new.flush_now = left.dirty_since().is_some();
            new.fold_owed = st.fold_owed || left.has_observation();
            new.replace_id = st.replace_id;
            new.flush_failures = st.flush_failures;
            new.last_flush_error.clone_from(&st.last_flush_error);
        }
        Arc::new(session)
    }

    fn close_legacy(&self, removed: bool) {
        let session = &self.leaving.session;
        let mut st = session.lock_state();
        session.closed.store(true, Ordering::SeqCst);
        if removed {
            st.fan(&serialize(&ServerFrame::Removed));
        }
        st.attaches.clear();
        st.cursors.clear();
    }

    pub(in crate::path_gate) fn close_held(self) {
        self.close_legacy(false);
        // No successor owns this session. Dropping the mark must not
        // restore the pre-move state on an unregistered drawing.
        self.leaving.session.lock_state().move_state = None;
    }
}

impl SceneRegistry {
    pub(in crate::path_gate) async fn checkpoint_move(
        &self,
        leaving: &Leaving,
        dest: &str,
        workspace: &Arc<Workspace>,
        writes: &SelfWrites,
        held: &Lease,
    ) -> Result<bool, ChanError> {
        let session = &leaving.session;
        let io = session.lock_io(self.covering(held, leaving.path())?).await;
        let record = Arc::clone(&session.record_lock).lock_owned().await;
        {
            let st = session.lock_state();
            leaving.check_flag(&st)?;
            if !st.session_state.is_dirty() && !st.recovery_pending {
                return Ok(true);
            }
        }
        let (ws, target, writer) = (Arc::clone(workspace), dest.to_owned(), Arc::clone(session));
        // Ordinary record capture clears debt before the write. Here debt
        // survives overflow, an uncertain store and a dropped caller.
        let (stored, io) = tokio::task::spawn_blocking(move || {
            let _record = record;
            let captured = {
                let mut st = writer.lock_state();
                st.recovery_pending = true;
                writer.record_for(&st)
            };
            let stored = if let Some(mut captured) = captured {
                let source_fits = recovery::fits(&captured);
                captured.path = target;
                let target_fits = recovery::fits(&captured);
                captured.path.clone_from(&writer.path);
                source_fits
                    && target_fits
                    && recovery::store_reported(&ws, &captured)
                        .into_result()
                        .is_ok()
            } else {
                recovery::remove(&ws, RecoveryKind::Scene, &writer.path).is_ok()
            };
            if stored {
                writer.lock_state().recovery_pending = false;
            }
            (stored, io)
        })
        .await
        .map_err(failed)?;
        if stored {
            return Ok(true);
        }
        let Some(job) = session.begin_flush() else {
            return Ok(false);
        };
        let ws = Arc::clone(workspace);
        let path = session.path.clone();
        if tokio::task::spawn_blocking(move || ws.ensure_writable(&path))
            .await
            .map_err(failed)?
            .is_err()
        {
            return Ok(false);
        }
        let reservation = writes.reserve_after_preflight(&session.path);
        let (ws, writer) = (Arc::clone(workspace), Arc::clone(session));
        let (published, io) = tokio::task::spawn_blocking(move || {
            let result = writer.publish_scene(&ws, &job, true);
            if let Ok(stat) = &result {
                writer.finish_flush(job.epoch, stat, &job.text);
            }
            (result, io)
        })
        .await
        .map_err(failed)?;
        if let Err(failure) = published {
            if matches!(failure.published, Published::No) {
                writes.cancel(reservation);
            }
            return Ok(false);
        }
        let record = Arc::clone(&session.record_lock).lock_owned().await;
        let (ws, writer) = (Arc::clone(workspace), Arc::clone(session));
        tokio::task::spawn_blocking(move || {
            let _held = (record, io);
            if !matches!(writer.lock_state().session_state, SessionState::Clean)
                || recovery::remove(&ws, RecoveryKind::Scene, &writer.path).is_err()
            {
                return false;
            }
            writer.lock_state().recovery_pending = false;
            true
        })
        .await
        .map_err(failed)
    }

    pub(in crate::path_gate) async fn capture_move(
        &self,
        leaving: &Leaving,
        dest: &str,
        held: &Lease,
    ) -> Result<Option<MoveSource>, ChanError> {
        let session = &leaving.session;
        let _io = session.lock_io(self.covering(held, leaving.path())?).await;
        let _record = session.record_lock.lock().await;
        let vouched = self
            .lock_sessions()
            .boards
            .witness(session)
            .map(|(image, _)| image);
        let mut st = session.lock_state();
        leaving.check_flag(&st)?;
        if st.recovery_pending {
            return Err(failed(format!(
                "uncheckpointed drawing at {}",
                session.path
            )));
        }
        let state = match &st.session_state {
            SessionState::Removed => return Ok(None),
            SessionState::Conflicted(_) => SourceState::Conflicted,
            state if state.is_dirty() => SourceState::Dirty,
            _ => SourceState::Clean,
        };
        let left = std::mem::replace(&mut st.session_state, SessionState::Removed);
        st.move_state = Some(MoveState::Marked {
            owner: leaving.owner,
            left,
        });
        Ok(Some(MoveSource {
            path: session.path.clone(),
            new_path: dest.to_owned(),
            kind: SourceKind::Drawing,
            state,
            vouched,
        }))
    }

    pub(in crate::path_gate) async fn end_move(
        &self,
        leaving: Leaving,
        dest: &str,
        intent: &str,
        held: &Lease,
    ) -> Result<SceneCarry, ChanError> {
        let session = &leaving.session;
        let _io = session.lock_io(self.covering(held, leaving.path())?).await;
        let _record = Arc::clone(&session.record_lock).lock_owned().await;
        if !leaving.owns_mark() {
            return Err(failed("the move no longer holds the marked drawing"));
        }
        let handoff = {
            let mut map = self.lock_sessions();
            if !map.contains(session) {
                return Err(failed("the marked drawing left the registry"));
            }
            map.sessions.remove(&session.path);
            map.boards.claim(session, intent)
        };
        {
            let mut st = session.lock_state();
            st.attaches.retain(|_, sink| {
                let Some(client) = &sink.client else {
                    return true;
                };
                let _ = sink
                    .outbox
                    .send(moved(&session.path, dest, client, intent, false));
                false
            });
            if st.attaches.is_empty() {
                session.closed.store(true, Ordering::SeqCst);
            }
        }
        Ok(SceneCarry {
            leaving,
            destination: dest.to_owned(),
            map: Arc::downgrade(&self.sessions),
            handoff,
        })
    }

    pub(in crate::path_gate) fn commit_scene(
        &self,
        carry: &SceneCarry,
        staged: Arc<SceneSession>,
    ) -> Result<(), ChanError> {
        let origin = staged
            .movement
            .as_ref()
            .ok_or_else(|| failed("missing drawing evidence"))?;
        if staged.path != carry.destination() || !Weak::ptr_eq(&origin.map, &carry.map) {
            return Err(failed("wrong drawing staged for the move"));
        }
        {
            let mut map = self.lock_sessions();
            map.insert_moved(&staged)?;
            map.boards.advance(
                &carry.handoff,
                carry.path(),
                &staged,
                &origin.landed,
                origin.relation,
            );
        }
        carry.close_legacy(true);
        Ok(())
    }

    pub(in crate::path_gate) fn unwind_scene(
        &self,
        carry: &SceneCarry,
        staged: &Arc<SceneSession>,
    ) {
        let mut map = self.lock_sessions();
        if map.contains(staged) {
            map.sessions.remove(&staged.path);
            map.boards.restore(&carry.handoff, &carry.leaving.session);
        }
    }

    pub(in crate::path_gate) fn abort_scenes(
        &self,
        carries: &[SceneCarry],
    ) -> Result<(), ChanError> {
        let sources: Vec<_> = carries
            .iter()
            .map(|carry| carry.rebuild(carry.path(), carry.leaving.session.movement.clone()))
            .collect();
        {
            let mut map = self.lock_sessions();
            // A retry must not encounter our own partial restoration.
            if let Some(source) = sources
                .iter()
                .find(|source| map.sessions.contains_key(&source.path))
            {
                return Err(failed(format!("another drawing holds {}", source.path)));
            }
            for (carry, source) in carries.iter().zip(sources) {
                map.boards.restore(&carry.handoff, &source);
                map.sessions.insert(source.path.clone(), source);
            }
        }
        for carry in carries {
            carry.close_legacy(false);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(in crate::path_gate) fn abort_scene(&self, carry: &SceneCarry) -> Result<(), ChanError> {
        self.abort_scenes(std::slice::from_ref(carry))
    }

    pub(in crate::path_gate) fn release_boards(&self, intent: &str) {
        self.lock_sessions().boards.release(intent);
    }

    pub(in crate::path_gate) fn hold_boards(&self, intent: &str) {
        self.lock_sessions().boards.hold(intent);
    }

    pub(in crate::path_gate) fn release_held_boards(
        &self,
        intent: &str,
        paths: &[String],
        done: bool,
    ) {
        self.lock_sessions()
            .boards
            .release_held(intent, paths, done);
    }

    pub(in crate::path_gate) fn wake_scenes(&self) {
        self.flush_wake.notify_one();
    }
}

impl Leaving {
    fn check_flag(&self, st: &SceneState) -> Result<(), ChanError> {
        if self.session.closed.load(Ordering::SeqCst)
            || !matches!(st.move_state, Some(MoveState::Flagged { owner }) if owner == self.owner)
        {
            return Err(failed("the move no longer holds the drawing"));
        }
        Ok(())
    }
}

impl SceneMap {
    fn contains(&self, session: &Arc<SceneSession>) -> bool {
        self.sessions
            .get(&session.path)
            .is_some_and(|live| Arc::ptr_eq(live, session))
    }

    fn insert_moved(&mut self, session: &Arc<SceneSession>) -> Result<(), ChanError> {
        if let Some(existing) = self.sessions.get(&session.path) {
            if Arc::ptr_eq(existing, session) {
                return Ok(());
            }
            if !existing.is_removed() {
                return Err(failed(format!("another drawing holds {}", session.path)));
            }
            self.boards.forget(existing);
        }
        self.sessions
            .insert(session.path.clone(), Arc::clone(session));
        Ok(())
    }
}

impl SceneSession {
    /// The io owner retains both the observation and its strict judgment
    /// through publication. A missing publication number is never filled
    /// in by looking at the destination after the write.
    pub(super) fn publish_scene(
        self: &Arc<Self>,
        workspace: &Workspace,
        job: &FlushJob,
        checkpoint: bool,
    ) -> Result<FileStat, WriteFailure> {
        let refused = |error| WriteFailure {
            error,
            published: Published::No,
        };
        let unavailable = || refused(failed("cannot verify the moved drawing"));
        let map = self
            .movement
            .as_ref()
            .map(|origin| origin.map.upgrade().ok_or_else(unavailable))
            .transpose()?;
        let witness = if let Some(map) = &map {
            let mut map = map.lock().unwrap_or_else(PoisonError::into_inner);
            if !map.contains(self) {
                return Err(unavailable());
            }
            map.boards.witness(self)
        } else {
            None
        };
        if witness.is_none() && !checkpoint {
            workspace
                .write_text_if_unchanged(
                    &self.path,
                    job.expected_mtime_ns,
                    job.expected_disk.as_deref(),
                    &job.text,
                )
                .map_err(refused)?;
            return workspace.stat(&self.path).map_err(|error| WriteFailure {
                error,
                published: Published::Unknown,
            });
        }
        let renew = |next| {
            if let Some(map) = &map {
                let mut map = map.lock().unwrap_or_else(PoisonError::into_inner);
                map.boards.renew(self, next);
            }
        };
        let observed = Landed::observe(workspace, &self.path);
        if let Some((image, proved)) = &witness {
            if !proved || observed.against(image) != Proof::Proved {
                renew(None);
                return Err(unavailable());
            }
        }
        let current_mtime_ns = observed.stat().and_then(|s| s.mtime_ns);
        if job.expected_mtime_ns.is_none()
            || current_mtime_ns != job.expected_mtime_ns
            || !self.matches_baseline(job, &observed)
        {
            return Err(refused(ChanError::WriteConflict { current_mtime_ns }));
        }
        let judgment = observed.judgment().map_err(refused)?;
        let published = Landed::write_judged(workspace, &self.path, judgment, &job.text)
            .inspect_err(|failure| {
                if matches!(failure.published, Published::Unknown) {
                    renew(None);
                }
            })?;
        let previous = witness
            .map(|(image, _)| image)
            .or_else(|| observed.evidence());
        let next = previous.and_then(|image| {
            image.renewed(
                &published.number()?.entry_id(),
                &job.text.len().to_string(),
                &format!("{:x}", Sha256::digest(job.text.as_bytes())),
            )
        });
        if checkpoint
            && !next.as_ref().is_some_and(|image| {
                Landed::observe(workspace, &self.path).against(image) == Proof::Proved
            })
        {
            renew(None);
            return Err(WriteFailure {
                error: failed("the drawing's checkpoint flush could not be proved"),
                published: Published::Unknown,
            });
        }
        renew(next);
        Ok(published.stat().clone())
    }

    fn matches_baseline(&self, job: &FlushJob, observed: &Observed) -> bool {
        let Some(bytes) = observed.bytes() else {
            return false;
        };
        if let Some(expected) = &job.expected_disk {
            return bytes == expected.as_bytes();
        }
        // A noncanonical seed and its serialization can differ. Compare
        // the same observed bytes to the original canonical baseline.
        std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| Scene::parse(text).ok())
            .is_some_and(|scene| scene.serialize_file() == self.lock_state().baseline.content)
    }
}

impl SceneRegistry {
    /// A redirect holds no path key. Its pointer check lies between two
    /// version reads, with neither leaf lock nesting under the scene map.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn resume_board(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        path: &str,
        window: &str,
        expected: u64,
        board: Board<'_>,
        binding: Binding,
        admission: Option<Lease>,
    ) -> Result<Option<SceneAttachHandle>, AttachError> {
        let target = &binding.session.path;
        let versions = || (self.gate.filter.version(), self.gate.fences().version());
        let before = versions();
        let target_proof = match binding.target(path) {
            Ok((intent, witness)) => {
                let (ws, at, image) = (Arc::clone(workspace), target.clone(), witness.clone());
                let cover = admission.as_ref().map(Lease::share);
                let proof = tokio::task::spawn_blocking(move || {
                    let _cover = cover;
                    Landed::observe(&ws, &at).against(&image)
                })
                .await
                .map_err(|_| AttachError::Busy)?;
                match proof {
                    Proof::Proved => Ok((intent, witness)),
                    Proof::Unobserved(_) => Err(AttachError::Busy),
                    Proof::Unproved(_) => Err(AttachError::MoveUnverified),
                }
            }
            Err(error) => Err(error),
        };
        let coverage = self
            .gate
            .filter
            .coverage(path)
            .or_else(|| self.gate.filter.coverage(target));
        let fenced = self.gate.fences().covers(path) || self.gate.fences().covers(target);
        let same = {
            let mut map = self.lock_sessions();
            map.contains(&binding.session) && map.boards.unchanged(expected, board, &binding)
        };
        if !self.gate.open_in(expected) || self.freezes.held() {
            return Err(AttachError::Busy);
        }
        if versions() != before {
            return Ok(None);
        }
        if matches!(coverage, Some(Coverage::Held(_))) {
            return Err(AttachError::MoveUnverified);
        }
        if !same {
            return Ok(None);
        }
        if fenced || coverage.is_some() {
            return Err(AttachError::Busy);
        }
        let (intent, witness) = target_proof?;
        let Some(lease) = admission else {
            return Err(AttachError::Moved(moved(
                path,
                target,
                board.client,
                intent,
                true,
            )));
        };
        let _io = binding.session.lock_io(lease.share()).await;
        #[cfg(test)]
        self.wait_at_read_gate().await;
        let (ws, at, image) = (Arc::clone(workspace), target.clone(), witness.clone());
        let final_proof = tokio::task::spawn_blocking(move || {
            let _lease = lease;
            Landed::observe(&ws, &at).against(&image)
        })
        .await
        .map_err(|_| AttachError::Busy)?;
        if before != versions() {
            return Ok(None);
        }
        match final_proof {
            Proof::Proved => {}
            Proof::Unobserved(Unobserved::Changed) => return Ok(None),
            Proof::Unobserved(_) => return Err(AttachError::Busy),
            Proof::Unproved(_) => return Err(AttachError::MoveUnverified),
        }
        let mut map = self.lock_sessions();
        if !map.contains(&binding.session)
            || !map.boards.unchanged(expected, board, &binding)
            || !self.gate.open_in(expected)
            || self.freezes.held()
        {
            return Ok(None);
        }
        self.register_attach(
            &mut map,
            Arc::clone(&binding.session),
            window,
            expected,
            Some((board, Some(&binding))),
        )
    }
}

impl SceneRegistry {
    /// Rebuild a checkpoint skipped by the opening scan. Neither a missing
    /// landing nor another object supplies a baseline for its unsaved scene.
    pub(in crate::path_gate) fn stage_cold_scene(
        &self,
        workspace: &Workspace,
        path: &str,
        landed: &Landed,
        relation: Relation,
    ) -> Result<Option<Arc<SceneSession>>, ChanError> {
        let record = match recovery::read(workspace, RecoveryKind::Scene, path)? {
            recovery::Stored::Record(record) => record,
            recovery::Stored::Missing => return Ok(None),
            recovery::Stored::Skipped => return Err(failed("drawing checkpoint missing")),
            recovery::Stored::Unusable(error) | recovery::Stored::Unreadable(error) => {
                return Err(error)
            }
        };
        let observed = Landed::observe(workspace, path);
        let disk = match observed.against(landed) {
            Proof::Unobserved(_) => return Err(failed("cannot observe moved drawing")),
            Proof::Proved | Proof::Unproved(chan_workspace::Unproved::Bytes)
                if relation != Relation::Contradicted =>
            {
                let bytes = observed.bytes().ok_or_else(|| failed("missing drawing"))?;
                let stat = observed
                    .stat()
                    .ok_or_else(|| failed("missing drawing stat"))?;
                Some((
                    std::str::from_utf8(bytes).map_err(failed)?.to_owned(),
                    stat.clone(),
                ))
            }
            _ => None,
        };
        let scene = SceneSession::from_recovery(path, disk, None, record).map_err(failed)?;
        {
            let mut st = scene.lock_state();
            st.flush_now = st.session_state.dirty_since().is_some();
        }
        scene
            .detached_at
            .store(now_unix_millis(), Ordering::Relaxed);
        Ok(Some(Arc::new(scene)))
    }

    /// A repair cannot lower the global block on a partial load. Keep all
    /// the sessions off-map until the generation's commit lease is held.
    pub(in crate::path_gate) async fn stage_recoveries(
        &self,
        workspace: &Arc<Workspace>,
        gone: GoneFiles,
        expected: u64,
        pass: &RepairPass,
    ) -> Result<Vec<Arc<SceneSession>>, ChanError> {
        if expected != pass.generation {
            return Err(failed("drawing recovery generation changed"));
        }
        let listed = Arc::clone(workspace);
        let paths = tokio::task::spawn_blocking(move || {
            recovery::list_for_repair(&listed, RecoveryKind::Scene)
        })
        .await
        .map_err(failed)??;
        let mut staged = Vec::new();
        for path in paths {
            if pass.coverage(&path).is_some() || self.get(&path).is_some() {
                continue;
            }
            let lease = self
                .gate
                .admit_repair(pass, vec![path.clone()])
                .await
                .map_err(|_| failed(format!("drawing recovery busy at {path}")))?;
            let ws = Arc::clone(workspace);
            let loaded = tokio::task::spawn_blocking(move || {
                let _lease = lease;
                load_recovery(&ws, &path, gone, true)
            })
            .await
            .map_err(failed)??;
            staged.extend(self.stage_loaded(loaded));
        }
        Ok(staged)
    }

    fn stage_loaded(&self, mut loaded: LoadedRecovery) -> Option<Arc<SceneSession>> {
        // A draft already exists even if a later step fails. Only
        // conflict notices have to wait for their session to exist.
        loaded
            .notices
            .retain(|notice| notice.conflict_baseline.is_none());
        self.keep_notices(loaded.notices);
        loaded.session.map(Arc::new)
    }

    pub(in crate::path_gate) fn refresh_recovered(
        &self,
        ws: &Arc<Workspace>,
        path: &str,
    ) -> Result<(), ChanError> {
        if self.get(path).is_none() {
            let loaded = load_recovery(ws, path, GoneFiles::Draft, true)?;
            if let Some(session) = self.stage_loaded(loaded) {
                self.register_staged(&[session])?;
            }
        }
        Ok(())
    }

    pub(in crate::path_gate) fn register_staged(
        &self,
        staged: &[Arc<SceneSession>],
    ) -> Result<(), ChanError> {
        {
            let mut map = self.lock_sessions();
            if staged.iter().any(|s| {
                map.sessions
                    .get(&s.path)
                    .is_some_and(|old| !old.is_removed())
            }) {
                return Err(failed("a drawing was registered during repair"));
            }
            for session in staged {
                if let Some(old) = map
                    .sessions
                    .insert(session.path.clone(), Arc::clone(session))
                {
                    map.boards.forget(&old);
                }
            }
        }
        self.keep_notices(
            staged
                .iter()
                .filter_map(|session| {
                    Some(KeptNotice {
                        notice: RecoveryNotice::Conflict {
                            path: session.path.clone(),
                        },
                        conflict_baseline: Some(session.conflict_baseline()?),
                    })
                })
                .collect(),
        );
        Ok(())
    }

    pub(in crate::path_gate) fn unwind_staged(&self, staged: &[Arc<SceneSession>]) {
        let mut map = self.lock_sessions();
        for session in staged {
            if map.contains(session) {
                map.sessions.remove(&session.path);
            }
        }
    }
}

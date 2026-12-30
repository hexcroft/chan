//! A move vouches for an object and its bytes. Only a checked adoption
//! or this history's own numbered publication can move that witness.

use super::*;
use crate::path_gate::moves::Carried;
use chan_workspace::{Landed, LookedFile, Observed, Proof, Unobserved, Unproved};
use lineage::Renewal;

#[derive(Default)]
pub(super) struct CheckedLoad {
    pub(super) file: Option<LookedFile>,
    pub(super) renewal: Option<Renewal>,
    pub(super) fresh: bool,
    proof: Option<Landed>,
}

/// Select exactly as a history switch does, without stabilizing, creating
/// a store, quarantining an image or removing an orphaned tail.
fn select_carried(workspace: &Workspace, path: &str) -> Result<Option<Image>, AttachError> {
    let busy = |_| AttachError::Busy;
    let stored = recovery::read(workspace, RecoveryKind::Document, path).map_err(busy)?;
    let selector = match &stored {
        recovery::Stored::Record(record)
            if matches!(
                record.lifecycle,
                RecoveryState::Dirty | RecoveryState::Conflicted { .. }
            ) =>
        {
            lineage::Selector::Pair {
                journal: record.journal.as_deref(),
                version: record.authority.version,
            }
        }
        recovery::Stored::Unreadable(_) => return Err(AttachError::Busy),
        recovery::Stored::Unusable(_) => return Err(AttachError::MoveUnverified),
        _ => lineage::Selector::Clean,
    };
    let Some(store) = recovery::existing_store(workspace).map_err(busy)? else {
        return Ok(None);
    };
    let key = lineage::Key::new(path).map_err(busy)?;
    let metadata = key.read(&store).map_err(busy)?;
    if matches!(metadata, lineage::Metadata::Damaged) {
        return Err(AttachError::MoveUnverified);
    }
    Ok(metadata.select(selector))
}

fn may_adopt(proof: Proof, renewed: bool) -> bool {
    matches!(proof, Proof::Unproved(Unproved::Bytes))
        || renewed && matches!(proof, Proof::Unproved(Unproved::Identity))
}

fn adoption(carried: &Carried, observed: &Observed) -> Option<Renewal> {
    let proof = Checkpoint::new(None, observed.stat()?.mtime_ns, observed.bytes()?);
    Some(Renewal::new(carried, observed.number()?, &proof))
}

fn refusal(named: bool) -> AttachError {
    if named {
        AttachError::MoveUnverified
    } else {
        AttachError::Task("the document's recovery record is left for a later load".into())
    }
}

/// The pair loader may stabilize a selector or retire a record. No such
/// work starts until the proof has succeeded. A fresh open can reuse a
/// clean path but never the old history for a contradicted file.
pub(super) fn check_load(
    workspace: &Workspace,
    path: &str,
    index: &lineage::index::Index,
    request: Option<(bool, Option<&str>)>,
    recovering: bool,
) -> Result<CheckedLoad, AttachError> {
    let (named, expected) = request.unwrap_or_default();
    let names_history = expected.is_some();
    if index.carried(path, None).is_none() {
        return Ok(CheckedLoad::default());
    }
    let image = select_carried(workspace, path).map_err(|err| match err {
        AttachError::MoveUnverified => refusal(named),
        error => error,
    })?;
    if expected.is_some_and(|epoch| image.as_ref().is_none_or(|image| image.id != epoch)) {
        return Err(AttachError::MoveUnverified);
    }
    let Some((image, carried)) = image.and_then(|image| {
        index
            .carried(path, Some(&image.id))
            .map(|carried| (image, carried))
    }) else {
        if names_history || recovering {
            return Err(refusal(named));
        }
        return Ok(CheckedLoad::default());
    };
    let vouched = image.vouched(&carried);
    let observed = Landed::observe(workspace, path);
    let proof = observed.against(&vouched);
    let mut checked = CheckedLoad::default();
    match proof {
        Proof::Proved => checked.proof = Some(vouched),
        Proof::Unobserved(_) => return Err(AttachError::Busy),
        _ if names_history
            && image.owner.is_none()
            && may_adopt(proof, image.renewed(&carried).is_some()) =>
        {
            checked.renewal = adoption(&carried, &observed);
            checked.proof = observed.evidence();
        }
        _ if !names_history && !recovering && image.owner.is_none() => {
            checked.fresh = true;
            if observed.bytes().is_none() {
                return Ok(checked);
            }
        }
        _ => return Err(refusal(named)),
    }
    if !observed
        .bytes()
        .is_some_and(|bytes| std::str::from_utf8(bytes).is_ok())
    {
        return Err(refusal(named));
    }
    checked.file = Some(
        observed
            .into_looked(workspace)
            .map_err(|_| AttachError::Busy)?,
    );
    Ok(checked)
}

impl DocRegistry {
    /// The lease and pin cover both read-only selection and any ensuing
    /// build. A cold session stays private until the registration commit.
    pub(super) async fn prove_carried(
        &self,
        workspace: &Arc<Workspace>,
        path: &str,
        guards: (Lease, lineage::index::Pin),
        request: AttachRequest<'_>,
        carried: &Carried,
    ) -> Result<(Lease, Arc<DocSession>, bool, Option<Landed>), AttachError> {
        let named = request.client.is_some();
        let names_history = named && request.resume.and_then(|r| r.epoch) == Some(&carried.epoch);
        let (lease, pin) = guards;
        if let Some(session) = self.get(path) {
            if session.lock_state().image.id != carried.epoch {
                if names_history {
                    return Err(AttachError::MoveUnverified);
                }
                return Ok((lease, session, false, None));
            }
            let io = session.lock_io(lease.share()).await;
            let proof = session
                .prove_live(workspace, carried, io, names_history)
                .await;
            match proof {
                Ok(proof) => return Ok((lease, session, false, proof)),
                Err(AttachError::MoveUnverified) if !names_history => {
                    // Only a session with no outstanding text can release
                    // the path to an unrelated history.
                    let io = session.lock_io(lease.share()).await;
                    let held = session.hold_slot().await;
                    if !held.slot.reapable() || session.holds_unwritten_text() {
                        return Err(refusal(named));
                    }
                    let mut sessions = self.lock_sessions();
                    if !sessions.get(path).is_some_and(|s| Arc::ptr_eq(s, &session)) {
                        return Err(AttachError::Busy);
                    }
                    let mut st = session.lock_state();
                    if !matches!(st.session_state, SessionState::Clean) || st.marked_by_move() {
                        return Err(AttachError::Busy);
                    }
                    session.closed.store(true, Ordering::SeqCst);
                    st.end_handles(None, true);
                    session.attach_count.store(0, Ordering::Relaxed);
                    sessions.remove(path);
                    drop(st);
                    drop(sessions);
                    drop(held);
                    drop(io);
                }
                Err(error) => return Err(error),
            }
        }
        let ws = Arc::clone(workspace);
        let path = path.to_owned();
        let index = self.histories.clone();
        let notices = Arc::clone(&self.notices);
        let expected = carried.epoch.clone();
        tokio::task::spawn_blocking(move || {
            let request = (named, names_history.then_some(expected.as_str()));
            let mut checked = check_load(&ws, &path, &index, Some(request), false)?;
            let proof = checked.proof.take();
            let mut session = load_checked(&ws, &path, &notices, &index, checked)?;
            if names_history && session.lock_state().image.id != expected {
                return Err(AttachError::MoveUnverified);
            }
            session.history_pin = Some(pin);
            session.histories = index;
            session
                .detached_at
                .store(now_unix_millis(), Ordering::Relaxed);
            Ok((lease, Arc::new(session), true, proof))
        })
        .await
        .map_err(|_| AttachError::Busy)?
    }
}

impl DocSession {
    pub(super) fn carried(&self) -> Option<Carried> {
        let epoch = self.lock_state().image.id.clone();
        self.histories.carried(&self.path, Some(&epoch))
    }

    fn hold_continuity(&self) {
        let mut st = self.lock_state();
        st.continuity_held = true;
        st.fold_owed = true;
    }

    async fn prove_live(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        carried: &Carried,
        io: IoGuard,
        names_history: bool,
    ) -> Result<Option<Landed>, AttachError> {
        let (vouched, renewed) = {
            let st = self.lock_state();
            (
                st.image.vouched(carried),
                st.image.renewed(carried).is_some(),
            )
        };
        let (ws, path) = (Arc::clone(workspace), self.path.clone());
        let observed = tokio::task::spawn_blocking(move || Landed::observe(&ws, &path))
            .await
            .map_err(|_| AttachError::Busy)?;
        let proof = observed.against(&vouched);
        match proof {
            Proof::Proved => {
                self.lock_state().continuity_held = false;
                Ok(Some(vouched))
            }
            Proof::Unobserved(_) => Err(AttachError::Busy),
            Proof::Unproved(Unproved::Absent) if names_history => {
                if absence_held(&mut self.lock_state()) {
                    self.mark_removed(workspace, None).await;
                }
                if self.is_removed() {
                    Ok(None)
                } else {
                    Err(AttachError::Busy)
                }
            }
            _ if names_history
                && may_adopt(proof, renewed)
                && matches!(self.lock_state().session_state, SessionState::Clean) =>
            {
                let evidence = observed.evidence().ok_or(AttachError::MoveUnverified)?;
                let renewal = adoption(carried, &observed).ok_or(AttachError::MoveUnverified)?;
                let file = checked_file(workspace, observed).await?;
                let (session, ws) = (Arc::clone(self), Arc::clone(workspace));
                // Once issued the fold owns the guard through its commit,
                // even if the requesting socket disappears.
                drop(
                    tokio::spawn(async move {
                        reconcile_observed(&session, &ws, file, Some(renewal), io).await
                    })
                    .await
                    .map_err(|_| AttachError::Busy)?,
                );
                let st = self.lock_state();
                if st.session_state.has_observation() {
                    Err(AttachError::Busy)
                } else if st.image.renewed(carried).is_some_and(|image| {
                    image.stamp().1 == evidence.stamp().1
                        && image.size() == evidence.size()
                        && image.sha256() == evidence.sha256()
                }) {
                    Ok(Some(evidence))
                } else {
                    Err(AttachError::MoveUnverified)
                }
            }
            _ => {
                self.hold_continuity();
                Err(AttachError::MoveUnverified)
            }
        }
    }

    pub(super) async fn final_carried(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        carried: &Carried,
        proof: &Landed,
        lease: &Lease,
    ) -> Result<bool, AttachError> {
        let _io = self.lock_io(lease.share()).await;
        let target = self
            .lock_state()
            .image
            .renewed(carried)
            .unwrap_or_else(|| proof.clone());
        let (ws, path) = (Arc::clone(workspace), self.path.clone());
        let result =
            tokio::task::spawn_blocking(move || Landed::observe(&ws, &path).against(&target))
                .await
                .map_err(|_| AttachError::Busy)?;
        match result {
            Proof::Proved => Ok(true),
            Proof::Unobserved(Unobserved::Fault) => Err(AttachError::Busy),
            _ => {
                self.hold_continuity();
                Ok(false)
            }
        }
    }
}

async fn checked_file(
    workspace: &Arc<Workspace>,
    observed: Observed,
) -> Result<Box<LookedFile>, AttachError> {
    let ws = Arc::clone(workspace);
    tokio::task::spawn_blocking(move || observed.into_looked(&ws).map(Box::new))
        .await
        .map_err(|_| AttachError::Busy)?
        .map_err(|_| AttachError::Busy)
}

pub(super) async fn reconcile_observed(
    session: &Arc<DocSession>,
    workspace: &Arc<Workspace>,
    file: Box<LookedFile>,
    renewal: Option<Renewal>,
    io: IoGuard,
) -> IoGuard {
    let Ok(text) = std::str::from_utf8(file.bytes()) else {
        session.hold_continuity();
        return io;
    };
    let stat = file.stat().clone();
    {
        let mut st = session.lock_state();
        st.fold_owed = false;
        if st.session_state.removal_observation().is_some() {
            st.session_state.clear_observation();
        }
    }
    reconcile_disk_text(
        session,
        workspace,
        text.to_owned(),
        stat,
        Some(file),
        renewal,
        io,
    )
    .await
}

impl DocSession {
    /// A re-read by the ordinary reconciler could fold a file swapped in
    /// after the comparison. Pass the observed handle to the fold instead.
    pub(super) async fn reconcile_carried(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        carried: &Carried,
        io: IoGuard,
    ) -> IoGuard {
        let (ws, path) = (Arc::clone(workspace), self.path.clone());
        let Ok(observed) = tokio::task::spawn_blocking(move || Landed::observe(&ws, &path)).await
        else {
            self.lock_state().fold_owed = true;
            return io;
        };
        let renewal = {
            let mut st = self.lock_state();
            let proof = observed.against(&st.image.vouched(carried));
            match proof {
                Proof::Proved => {
                    st.continuity_held = false;
                    None
                }
                _ if matches!(st.session_state, SessionState::Clean)
                    && may_adopt(proof, st.image.renewed(carried).is_some()) =>
                {
                    adoption(carried, &observed)
                }
                _ => {
                    st.fold_owed = true;
                    st.continuity_held |= matches!(proof, Proof::Unproved(_));
                    return io;
                }
            }
        };
        match checked_file(workspace, observed).await {
            Ok(file) => reconcile_observed(self, workspace, file, renewal, io).await,
            Err(_) => {
                self.lock_state().fold_owed = true;
                io
            }
        }
    }

    /// An interrupted writer cannot prove which file it published by
    /// reading its own bytes at the name. A different side still enters
    /// the protected conflict, leaving the history's proof alone.
    pub(super) fn carried_guarded_look(
        &self,
        workspace: &Workspace,
        carried: &Carried,
        intent: &journal::Intent,
    ) -> GuardedLook {
        let observed = Landed::observe(workspace, &self.path);
        let proof = observed.against(&self.lock_state().image.vouched(carried));
        if matches!(proof, Proof::Unobserved(_)) {
            return GuardedLook::NoLook;
        }
        if proof != Proof::Proved {
            self.hold_continuity();
        } else {
            self.lock_state().continuity_held = false;
        }
        if proof == Proof::Unproved(Unproved::Absent) {
            return GuardedLook::Side {
                hash: content_hash(REMOVED_DISK_MARKER),
                mtime_ns: None,
            };
        }
        let Some(bytes) = observed.bytes() else {
            return GuardedLook::NoLook;
        };
        if bytes.len() as u64 == intent.len && journal::sha256_hex(bytes) == intent.sha256 {
            if proof != Proof::Proved {
                return GuardedLook::NoLook;
            }
            return match observed.into_looked(workspace) {
                Ok(file) => GuardedLook::Target(Box::new(file)),
                Err(_) => GuardedLook::NoLook,
            };
        }
        match std::str::from_utf8(bytes) {
            Ok(text) => GuardedLook::Side {
                hash: document_disk_hash(text),
                mtime_ns: observed.stat().and_then(|stat| stat.mtime_ns),
            },
            Err(_) => GuardedLook::NoLook,
        }
    }

    pub(super) fn carried_reload(
        &self,
        workspace: &Workspace,
        carried: &Carried,
    ) -> Option<(DiskRead, Option<Renewal>)> {
        let observed = Landed::observe(workspace, &self.path);
        let renewal = {
            let mut st = self.lock_state();
            let proof = observed.against(&st.image.vouched(carried));
            match proof {
                Proof::Proved => {
                    st.continuity_held = false;
                    None
                }
                _ if matches!(st.session_state, SessionState::Clean)
                    && may_adopt(proof, st.image.renewed(carried).is_some()) =>
                {
                    adoption(carried, &observed)
                }
                _ => {
                    st.continuity_held |= matches!(proof, Proof::Unproved(_));
                    return None;
                }
            }
        };
        let file = observed.into_looked(workspace).ok()?;
        Some((disk_read_of(Look::Present(file))?, renewal))
    }
}

pub(super) enum WriterCheck {
    Ready(FlushJob, Option<Carried>),
    Conflict(Box<LookedFile>),
    Refused,
}

impl DocSession {
    /// Check continuity and the writer's own predicate on the same read,
    /// before an intent is recorded. A failed CAS hands that very read to
    /// reconciliation, without a second opportunity to pick up another file.
    pub(super) async fn check_writer(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        mut job: FlushJob,
    ) -> WriterCheck {
        let Some(carried) = self.carried() else {
            self.lock_state().continuity_held = false;
            return WriterCheck::Ready(job, None);
        };
        let (vouched, baseline) = {
            let st = self.lock_state();
            let baseline = st.image.checkpoint.as_ref().filter(|proof| {
                proof.version == Some(st.baseline.authority_version)
                    && proof.mtime_ns == st.baseline.mtime_ns.map(|ns| ns.to_string())
            });
            (st.image.vouched(&carried), baseline.cloned())
        };
        let session = Arc::clone(self);
        let ws = Arc::clone(workspace);
        tokio::task::spawn_blocking(move || {
            let observed = Landed::observe(&ws, &session.path);
            if observed.against(&vouched) != Proof::Proved {
                session.hold_continuity();
                return WriterCheck::Refused;
            }
            session.lock_state().continuity_held = false;
            let (Some(bytes), Some(stat)) = (observed.bytes(), observed.stat()) else {
                return WriterCheck::Refused;
            };
            let matches = if job.overwrite {
                matches!(&job.judged, Some(JudgedSide::File(previous)) if observed.matches_judgment(previous))
                    && matches!(job.over, Over::Kept { len, sha256 }
                        if len == stat.size && observed.evidence().is_some_and(|image| image.sha256() == sha256))
            } else {
                job.expected_mtime_ns.is_some()
                    && job.expected_mtime_ns == stat.mtime_ns
                    && match (&job.expected_disk, &job.over) {
                        (Some(text), _) => text.as_bytes() == bytes,
                        (None, Over::Baseline(original)) => {
                            baseline.is_none_or(|proof| proof.matches(bytes))
                                && std::str::from_utf8(bytes).is_ok_and(|raw| normalize_lf(raw.to_owned()) == *original)
                        }
                        _ => false,
                    }
            };
            if !matches {
                if !job.overwrite {
                    if let Ok(file) = observed.into_looked(&ws) {
                        return WriterCheck::Conflict(Box::new(file));
                    }
                }
                return WriterCheck::Refused;
            }
            let Ok(judgment) = observed.judgment() else {
                return WriterCheck::Refused;
            };
            job.judged = Some(JudgedSide::File(judgment));
            WriterCheck::Ready(job, Some(carried))
        }).await.unwrap_or(WriterCheck::Refused)
    }

    /// Both folder checks belong to the upload's own stage. Only after
    /// proving its pre-body judgment can the strict observation take over
    /// for the comparison immediately before publication.
    pub(super) fn upload_checkpoint(
        &self,
        workspace: &Workspace,
        body: &mut UploadBody,
        carried: Option<&Carried>,
    ) -> Result<Option<Checkpoint>, ChanError> {
        let Some(carried) = carried else {
            return judged_file(workspace, &self.path, body);
        };
        if !workspace.staged_folder_is_named(&body.staged)? {
            return Ok(None);
        }
        let observed = Landed::observe(workspace, &self.path);
        if observed.against(&self.lock_state().image.vouched(carried)) != Proof::Proved {
            self.hold_continuity();
            return Ok(None);
        }
        self.lock_state().continuity_held = false;
        if !observed.matches_judgment(&body.judgment) {
            return Ok(None);
        }
        body.body
            .as_mut()
            .expect("the upload still owns its temporary")
            .judgment = observed.judgment()?;
        Ok(observed.bytes().map(|bytes| {
            Checkpoint::new(None, observed.stat().and_then(|stat| stat.mtime_ns), bytes)
        }))
    }
}

pub(super) fn numbered(
    publication: chan_workspace::PublishedFile,
    carried: &Carried,
    text: &str,
) -> (FileStat, Option<Renewal>) {
    let stat = publication.stat().clone();
    let renewal = publication.number().map(|number| {
        let proof = Checkpoint::new(None, stat.mtime_ns, text.as_bytes());
        Renewal::new(carried, number, &proof)
    });
    (stat, renewal)
}

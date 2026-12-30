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
pub(super) fn select_carried(
    workspace: &Workspace,
    path: &str,
) -> Result<Option<Image>, AttachError> {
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

pub(super) fn clean(state: &SessionState) -> bool {
    matches!(
        state,
        SessionState::Clean
            | SessionState::Observing {
                dirty_since: None,
                ..
            }
    )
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
    check_with(
        workspace,
        path,
        |epoch| index.carried(path, epoch),
        request,
        recovering,
    )
}

pub(super) fn check_with(
    workspace: &Workspace,
    path: &str,
    carried: impl Fn(Option<&str>) -> Option<Carried>,
    request: Option<(bool, Option<&str>)>,
    recovering: bool,
) -> Result<CheckedLoad, AttachError> {
    let (named, expected) = request.unwrap_or_default();
    let names_history = expected.is_some();
    if carried(None).is_none() {
        return Ok(CheckedLoad::default());
    }
    let image = select_carried(workspace, path).map_err(|err| match err {
        AttachError::MoveUnverified => refusal(named),
        error => error,
    })?;
    if expected.is_some_and(|epoch| image.as_ref().is_none_or(|image| image.id != epoch)) {
        return Err(AttachError::MoveUnverified);
    }
    let Some(image) = image else {
        if names_history || recovering {
            return Err(refusal(named));
        }
        return Ok(CheckedLoad::default());
    };
    // A reuse can have its own acknowledged edits while a redirect for
    // an earlier occupant is still alive. Recovery belongs to that pair.
    let Some(carried) = carried(Some(&image.id)) else {
        return if names_history {
            Err(AttachError::MoveUnverified)
        } else {
            Ok(CheckedLoad::default())
        };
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
    if observed
        .bytes()
        .is_none_or(|bytes| std::str::from_utf8(bytes).is_err())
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
                    if !clean(&st.session_state) || st.marked_by_move() {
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
            session.history_pin = Mutex::new(Some(pin));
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
            Proof::Unproved(Unproved::Absent)
                if names_history && clean(&self.lock_state().session_state) =>
            {
                if absence_held(&mut self.lock_state()) {
                    // A push can commit while we wait. A resume cannot
                    // turn that edit into a conflict over the missing file.
                    let held = self.hold_slot().await;
                    if !self.closed.load(Ordering::SeqCst)
                        && clean(&self.lock_state().session_state)
                    {
                        self.remove_clean_held(workspace, held, None).await;
                    }
                }
                if self.is_removed() {
                    Ok(None)
                } else if clean(&self.lock_state().session_state) {
                    Err(AttachError::Busy)
                } else {
                    self.hold_continuity();
                    Err(AttachError::MoveUnverified)
                }
            }
            _ if names_history
                && may_adopt(proof, renewed)
                && clean(&self.lock_state().session_state) =>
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
            Proof::Unobserved(Unobserved::Changed) => Ok(false),
            Proof::Unproved(_) => {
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
                _ if !st.continuity_held
                    && clean(&st.session_state)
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
            let reason = match proof {
                Proof::Unproved(Unproved::CannotBeRead) => "file outside the text read limit",
                Proof::Unproved(Unproved::Kind) => "not a regular file",
                _ => return GuardedLook::NoLook,
            };
            return GuardedLook::Side {
                hash: unreadable_hash_without_stat(&reason),
                mtime_ns: None,
            };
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
        let stat = observed.stat().expect("observed bytes have a stat");
        let hash = match std::str::from_utf8(bytes) {
            Ok(text) => document_disk_hash(text),
            Err(_) => unreadable_disk_hash(stat, &observed.text_error().expect("non-text bytes")),
        };
        GuardedLook::Side {
            hash,
            mtime_ns: stat.mtime_ns,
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
                _ if clean(&st.session_state)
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
    Ready(Box<(FlushJob, Option<Carried>)>),
    Conflict(Box<LookedFile>),
    Unproved,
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
            return WriterCheck::Ready(Box::new((job, None)));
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
            match observed.against(&vouched) {
                Proof::Proved => session.lock_state().continuity_held = false,
                Proof::Unobserved(_) => return WriterCheck::Refused,
                Proof::Unproved(_) => {
                    session.hold_continuity();
                    return WriterCheck::Unproved;
                }
            }
            let (Some(bytes), Some(stat)) = (observed.bytes(), observed.stat()) else {
                return WriterCheck::Refused;
            };
            let matches = if job.overwrite {
                matches!(&job.judged, Some(JudgedSide::File(previous)) if observed.matches_judgment(previous))
                    && match job.over {
                        Over::Kept { len, sha256 } =>
                            len == stat.size && observed.evidence().is_some_and(|image| image.sha256() == sha256),
                        // A side saved whole has only its strict judgment.
                        Over::Nothing => true,
                        Over::Absent | Over::Baseline(_) => false,
                    }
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
            WriterCheck::Ready(Box::new((job, Some(carried))))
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
        let proof = observed.against(&self.lock_state().image.vouched(carried));
        match proof {
            Proof::Proved => self.lock_state().continuity_held = false,
            Proof::Unobserved(_) => return Ok(None),
            Proof::Unproved(_) => {
                self.hold_continuity();
                return Ok(None);
            }
        }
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

#[cfg(test)]
pub(super) mod tests {
    use super::super::tests::{fixture, Fixture};
    use super::*;
    use chan_workspace::move_hooks::{self, Point};
    use chan_workspace::sidecar_store::stages::Stage;
    use std::fs;

    const PATH: &str = "b.md";

    pub(in super::super) fn carry(fx: &Fixture, path: &str, epoch: String) -> Carried {
        let carry = Carried {
            epoch,
            intent_id: "a".repeat(32),
            landed: Landed::observe(&fx.workspace, path).evidence().unwrap(),
        };
        fx.registry.gate.moves.seed("a.md", path, carry.clone());
        carry
    }

    fn cold(raw: &str) -> (Fixture, move_hooks::Fed, Carried) {
        let fx = fixture(&[(PATH, "seed")]);
        let volume = move_hooks::volume(fx.workspace.root());
        fs::write(fx.root.path().join(PATH), raw).unwrap();
        let time = fx.workspace.stat(PATH).unwrap().mtime_ns;
        let epoch = seed_cold_checkpoint(&fx.workspace, PATH, raw.as_bytes(), time, 0);
        let carried = carry(&fx, PATH, epoch);
        (fx, volume, carried)
    }

    pub(in super::super) async fn probe(
        fx: &Fixture,
        path: &str,
        carry: &Carried,
        version: u64,
        text: &str,
    ) -> Result<DocAttachHandle, AttachError> {
        fx.registry
            .attach_wire(
                &fx.workspace,
                path,
                "probe",
                Some(Resume {
                    version,
                    epoch: Some(&carry.epoch),
                }),
                Some("reader"),
                Some(&journal::sha256_hex(text.as_bytes())),
                false,
            )
            .await
    }

    async fn edit(fx: &Fixture, page: &DocAttachHandle, text: &str) {
        let image = page.session.lock_state().image.clone();
        let before = page.session.lock_state().text.clone();
        page.push_wire_at(
            Instant::now(),
            Ok(&fx.workspace),
            image.version,
            Some(&image.id),
            vec![WireUpdate {
                client_id: "reader".into(),
                seq: Some((image.version + 1).into()),
                changes: synthetic_changes(&before, text, "reader", DiffBudget::OffLock),
            }],
        )
        .await
        .unwrap();
        assert_eq!(page.session.lock_state().text, text);
    }

    async fn pass(fx: &Fixture, page: &DocAttachHandle) {
        page.session.lock_state().flush_now = true;
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
    }

    pub(in super::super) async fn restart(fx: &mut Fixture, path: &str, carry: &Carried) {
        fx.registry = Arc::new(DocRegistry::new());
        fx.registry.gate.moves.seed("a.md", path, carry.clone());
        fx.registry.load_recoveries(&fx.workspace).await;
    }

    fn saved(fx: &Fixture) -> Vec<Option<Vec<u8>>> {
        let key = lineage::Key::new(PATH).unwrap();
        [
            key.record.as_str(),
            key.tail.as_str(),
            "v1/documents/b.md.json",
            "v1/documents/b.md.journal",
        ]
        .into_iter()
        .map(|item| {
            let file = fx.workspace.paths().editor_sessions.join(item);
            file.try_exists().unwrap().then(|| fs::read(file).unwrap())
        })
        .collect()
    }

    fn rewrite(at: &std::path::Path, text: &str, replace: bool) {
        let modified = fs::metadata(at).unwrap().modified().unwrap();
        let new = at.with_extension("pending");
        let target = if replace { new.as_path() } else { at };
        fs::write(target, text).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(target)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        if replace {
            fs::rename(new, at).unwrap();
        }
    }

    pub(in super::super) fn assert_renewed(fx: &Fixture, path: &str, carried: &Carried) {
        let image = select_carried(&fx.workspace, path).unwrap().unwrap();
        assert_eq!(image.id, carried.epoch);
        let renewal = image.renewed(carried).expect("the persisted renewal");
        assert_eq!(
            Landed::observe(&fx.workspace, path).against(&renewal),
            Proof::Proved
        );
    }

    #[tokio::test]
    async fn a_carried_target_without_its_lineage_answers_move_unverified() {
        for cause in ["other", "missing", "damaged", "io"] {
            let (fx, _volume, carried) = cold("base");
            let root = &fx.workspace.paths().editor_sessions;
            let key = lineage::Key::new(PATH).unwrap();
            let record = root.join(&key.record);
            fs::write(root.join(&key.tail), b"keep this tail").unwrap();
            match cause {
                "other" => {
                    seed_cold_checkpoint(&fx.workspace, PATH, b"base", None, 0);
                }
                "missing" => fs::remove_file(&record).unwrap(),
                "damaged" => fs::write(&record, b"{").unwrap(),
                _ => {}
            }
            fx.registry.ensure_inventory(&fx.workspace).await;
            let before = saved(&fx);
            let _failure = (cause == "io")
                .then(|| move_hooks::fail_at(root, &key.record, Point::Store(Stage::ReadOpen), 1));
            let result = probe(&fx, PATH, &carried, 0, "base").await;
            if cause == "io" {
                assert!(matches!(result, Err(AttachError::Busy)));
            } else {
                assert!(
                    matches!(result, Err(AttachError::MoveUnverified)),
                    "{cause}"
                );
            }
            assert!(fx.registry.get(PATH).is_none());
            assert_eq!(saved(&fx), before);
            assert!(!root.join("lineage/bad").try_exists().unwrap());
        }
    }

    #[tokio::test]
    async fn a_carried_target_replaced_after_lookup_answers_move_unverified() {
        let (fx, _volume, carried) = cold("base");
        let page = probe(&fx, PATH, &carried, 0, "base").await.unwrap();
        edit(&fx, &page, "ours").await;
        assert!(matches!(
            probe(&fx, "a.md", &carried, 1, "ours").await,
            Err(AttachError::Moved { to, .. }) if to == PATH
        ));
        let before = saved(&fx);
        rewrite(&fx.root.path().join(PATH), "twin", true);
        assert!(matches!(
            probe(&fx, PATH, &carried, 1, "ours").await,
            Err(AttachError::MoveUnverified)
        ));
        assert_eq!(page.session.epoch(), carried.epoch);
        assert_eq!(page.session.attach_count(), 1);
        assert_eq!(saved(&fx), before);
    }

    #[tokio::test]
    async fn a_missing_carried_target_keeps_unwritten_text_and_refuses_the_resume() {
        for conflicted in [false, true] {
            let (fx, _volume, carried) = cold("base");
            let page = probe(&fx, PATH, &carried, 0, "base").await.unwrap();
            edit(&fx, &page, "ours").await;
            if conflicted {
                page.session
                    .test_force_conflict("theirs".into(), &fx.workspace.stat(PATH).unwrap());
            }
            let before = saved(&fx);
            fs::remove_file(fx.root.path().join(PATH)).unwrap();
            for _ in 0..2 {
                assert!(matches!(
                    probe(&fx, PATH, &carried, 1, "ours").await,
                    Err(AttachError::MoveUnverified)
                ));
            }
            let st = page.session.lock_state();
            assert!(st.continuity_held);
            assert_eq!(st.text, "ours");
            assert_eq!(
                matches!(st.session_state, SessionState::Conflicted(_)),
                conflicted
            );
            assert!(st.session_state.is_dirty());
            assert_eq!(saved(&fx), before);
        }
    }

    #[tokio::test]
    async fn a_missing_carried_target_does_not_conflict_a_push_committed_before_removal() {
        let (fx, _volume, carried) = cold("base");
        let page = probe(&fx, PATH, &carried, 0, "base").await.unwrap();
        fs::remove_file(fx.root.path().join(PATH)).unwrap();
        assert!(matches!(
            probe(&fx, PATH, &carried, 0, "base").await,
            Err(AttachError::Busy)
        ));
        page.session.test_backdate_pending_removal();
        let (entered, at_commit) = tokio::sync::oneshot::channel();
        let (allow, release) = tokio::sync::oneshot::channel();
        page.session
            .test_hold_next_push_commit(RecordGate { entered, release });
        let retry = async {
            at_commit.await.unwrap();
            let waiting = page.session.test_on_next_slot_wait();
            let (result, ()) = tokio::join!(probe(&fx, PATH, &carried, 0, "base"), async {
                tokio::time::timeout(Duration::from_secs(10), waiting)
                    .await
                    .expect("the removal waits for the push")
                    .unwrap();
                allow.send(()).unwrap();
            });
            result
        };
        let ((), result) = tokio::join!(edit(&fx, &page, "ours"), retry);
        assert!(matches!(result, Err(AttachError::MoveUnverified)));
        let st = page.session.lock_state();
        assert!(st.continuity_held);
        assert!(st.session_state.dirty_since().is_some());
        assert_eq!(st.text, "ours");
    }

    #[tokio::test]
    async fn a_carried_guard_recognizes_a_non_text_side_without_adopting_an_unproved_target() {
        let (fx, _volume, carried) = cold("base");
        let page = probe(&fx, PATH, &carried, 0, "base").await.unwrap();
        let intent = journal::Intent::pending(1, "ours");
        let look = || {
            page.session
                .carried_guarded_look(&fx.workspace, &carried, &intent)
        };
        let file = fx.root.path().join(PATH);
        fs::write(&file, b"ours").unwrap();
        assert!(matches!(look(), GuardedLook::NoLook));
        fs::write(&file, b"\xffabc").unwrap();
        let GuardedLook::Side { hash, mtime_ns } = look() else {
            panic!("non-UTF-8 bytes differ from the guarded target");
        };
        let side = fx.workspace.classify_side(PATH);
        let stat = side.stat().unwrap();
        assert_eq!(hash, unreadable_disk_hash(stat, side.words().unwrap()));
        assert_eq!(mtime_ns, stat.mtime_ns);
        drop(side);
        fs::File::create(&file)
            .unwrap()
            .set_len(51 * 1024 * 1024)
            .unwrap();
        assert!(matches!(look(), GuardedLook::Side { .. }));
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        assert!(matches!(look(), GuardedLook::Side { .. }));
        assert!(page.session.lock_state().continuity_held);
        assert!(page.session.lock_state().image.renewal.is_none());
    }

    #[tokio::test]
    async fn a_carried_target_proves_identity_while_it_is_the_landed_file() {
        for dirty in [true, false] {
            let (fx, _volume, carried) = cold("base");
            let page = probe(&fx, PATH, &carried, 0, "base").await.unwrap();
            if dirty {
                edit(&fx, &page, "ours").await;
            }
            let before = saved(&fx);
            rewrite(&fx.root.path().join(PATH), "base", true);
            assert!(matches!(
                probe(&fx, PATH, &carried, 0, "base").await,
                Err(AttachError::MoveUnverified)
            ));
            assert_eq!(saved(&fx), before);
            assert_eq!(page.session.attach_count(), 1);
            assert!(page.session.lock_state().continuity_held);
        }
    }

    #[tokio::test]
    async fn a_carried_target_proves_its_bytes() {
        for (new, token) in [("edit", true), ("longer", true), ("edit", false)] {
            let (fx, _volume, carried) = cold("base");
            let page = probe(&fx, PATH, &carried, 0, "base").await.unwrap();
            edit(&fx, &page, "ours").await;
            if !token {
                page.session.lock_state().flushed_mtime_ns = None;
            }
            rewrite(&fx.root.path().join(PATH), new, false);
            assert!(matches!(
                probe(&fx, PATH, &carried, 1, "ours").await,
                Err(AttachError::MoveUnverified)
            ));
            assert_eq!(page.session.lock_state().text, "ours");
            assert_eq!(page.session.attach_count(), 1);
        }
    }

    #[tokio::test]
    async fn a_clean_carried_target_folds_an_external_edit_under_the_attach() {
        for (published, replace) in [(false, false), (false, true), (true, true)] {
            let (fx, _volume, carried) = cold("base");
            let page = probe(&fx, PATH, &carried, 0, "base").await.unwrap();
            if published {
                edit(&fx, &page, "ours").await;
                pass(&fx, &page).await;
                assert_renewed(&fx, PATH, &carried);
            }
            rewrite(&fx.root.path().join(PATH), "edit", replace);
            let base = if published { "ours" } else { "base" };
            let result = probe(&fx, PATH, &carried, u64::from(published), base).await;
            if replace && !published {
                assert!(matches!(result, Err(AttachError::MoveUnverified)));
                assert_eq!(page.session.lock_state().text, "base");
                continue;
            }
            let mut attached = result.unwrap();
            assert!(attached.resumed());
            let OutItem::Frame(frame) = attached.take_items().try_recv().unwrap() else {
                panic!("expected the resume");
            };
            let answer: serde_json::Value = serde_json::from_str(&frame).unwrap();
            assert_eq!(answer["type"], "updates");
            assert_eq!(answer["updates"][0]["clientID"], "$disk");
            assert_eq!(page.session.lock_state().text, "edit");
            assert_renewed(&fx, PATH, &carried);
        }
    }

    #[tokio::test]
    async fn a_clean_carried_target_can_finish_corroborating_an_empty_file() {
        let (fx, _volume, carried) = cold("base");
        let page = probe(&fx, PATH, &carried, 0, "base").await.unwrap();
        rewrite(&fx.root.path().join(PATH), "", false);
        assert!(matches!(
            probe(&fx, PATH, &carried, 0, "base").await,
            Err(AttachError::Busy)
        ));
        *page
            .session
            .lock_state()
            .session_state
            .content_observation_mut()
            .unwrap() = Instant::now() - CORROBORATE_AFTER - Duration::from_millis(5);
        assert!(probe(&fx, PATH, &carried, 0, "base")
            .await
            .unwrap()
            .resumed());
        assert_eq!(page.session.lock_state().text, "");
        assert_renewed(&fx, PATH, &carried);
    }

    #[tokio::test]
    async fn an_unnumbered_publication_cannot_renew_a_move() {
        for earlier in [true, false] {
            let (fx, _volume, carried) = cold("base");
            let page = probe(&fx, PATH, &carried, 0, "base").await.unwrap();
            if earlier {
                edit(&fx, &page, "one").await;
                pass(&fx, &page).await;
                assert_renewed(&fx, PATH, &carried);
            }
            let prior = page.session.lock_state().image.renewal.clone();
            edit(&fx, &page, "two").await;
            let fault = move_hooks::fail_at(fx.workspace.root(), PATH, Point::NumberedCompare, 1);
            pass(&fx, &page).await;
            drop(fault);
            assert_eq!(fx.workspace.read_text(PATH).unwrap(), "two");
            assert_eq!(page.session.lock_state().image.renewal, prior);
            assert_eq!(
                select_carried(&fx.workspace, PATH)
                    .unwrap()
                    .unwrap()
                    .renewal,
                prior
            );
            if !earlier {
                assert!(matches!(
                    probe(&fx, PATH, &carried, 1, "two").await,
                    Err(AttachError::MoveUnverified)
                ));
            }
        }
    }

    #[tokio::test]
    async fn a_change_after_the_proof_sends_the_attach_back_to_its_proof() {
        // Each successful observation lists the name on both walks. Swap
        // before the final observation or between its read and closing
        // walk. A swap inside read itself can instead fail the stat check.
        for (point, after, total) in [(Point::ObserveList, 2, 6), (Point::ObserveRewalk, 1, 3)] {
            let (fx, _volume, carried) = cold("base");
            let root = fx.workspace.root().to_path_buf();
            let count = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&count);
            let _hook = move_hooks::observe(move |reached| {
                if reached.scope == root
                    && reached.item == PATH
                    && reached.point == point
                    && seen.fetch_add(1, Ordering::SeqCst) == after
                {
                    rewrite(&root.join(PATH), "base", true);
                }
                Ok(())
            });
            let result = probe(&fx, PATH, &carried, 0, "base").await.map(drop);
            assert!(
                matches!(result, Err(AttachError::MoveUnverified)),
                "{point:?}: {result:?}"
            );
            assert_eq!(count.load(Ordering::SeqCst), total, "{point:?}");
            assert!(fx.registry.get(PATH).is_none());
        }
    }

    #[tokio::test]
    async fn cold_and_restarted_carried_targets_prove_from_disk_evidence() {
        let (mut fx, _volume, carried) = cold("base");
        let page = probe(&fx, PATH, &carried, 0, "base").await.unwrap();
        assert!(page.resumed());
        drop(page);
        fx.registry.test_reap_detached(PATH);
        let page = probe(&fx, PATH, &carried, 0, "base").await.unwrap();
        edit(&fx, &page, "ours").await;
        pass(&fx, &page).await;
        drop(page);
        restart(&mut fx, PATH, &carried).await;
        let page = probe(&fx, PATH, &carried, 1, "ours").await.unwrap();
        assert!(page.resumed());
        assert_renewed(&fx, PATH, &carried);
        edit(&fx, &page, "next").await;
        drop(page);
        let before = saved(&fx);
        rewrite(&fx.root.path().join(PATH), "twin", true);
        for _ in 0..2 {
            restart(&mut fx, PATH, &carried).await;
            fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
            assert!(fx.registry.get(PATH).is_none());
            assert!(matches!(
                probe(&fx, PATH, &carried, 2, "next").await,
                Err(AttachError::MoveUnverified)
            ));
            assert_eq!(saved(&fx), before);
        }
    }

    #[tokio::test]
    async fn a_reused_carried_path_recovers_the_new_historys_edits() {
        let (mut fx, _volume, carried) = cold("base");
        rewrite(&fx.root.path().join(PATH), "twin", true);
        let page = fx
            .registry
            .attach_wire(
                &fx.workspace,
                PATH,
                "new",
                None,
                Some("reader"),
                None,
                false,
            )
            .await
            .unwrap();
        let epoch = page.session.epoch();
        assert_ne!(epoch, carried.epoch);
        edit(&fx, &page, "unwritten").await;
        drop(page);
        restart(&mut fx, PATH, &carried).await;
        let current = fx.registry.get(PATH).expect("the new occupant's pair");
        assert_eq!(current.epoch(), epoch);
        assert_eq!(current.lock_state().text, "unwritten");
        assert!(matches!(
            probe(&fx, PATH, &carried, 0, "base").await,
            Err(AttachError::MoveUnverified)
        ));
    }

    #[tokio::test]
    async fn ordinary_loads_and_reconciles_never_renew_a_carried_target() {
        for dirty in [false, true] {
            let (fx, _volume, carried) = cold("base");
            let page = probe(&fx, PATH, &carried, 0, "base").await.unwrap();
            if dirty {
                edit(&fx, &page, "ours").await;
            }
            let before = saved(&fx);
            rewrite(&fx.root.path().join(PATH), "base", true);
            if dirty {
                pass(&fx, &page).await;
                assert!(page.session.lock_state().last_flush_error.is_some());
            } else {
                fx.registry.reconcile_all(&fx.workspace).await;
                assert!(page.session.lock_state().fold_owed);
            }
            assert!(page.session.lock_state().continuity_held);
            assert_eq!(saved(&fx), before);
            assert_eq!(fx.workspace.read_text(PATH).unwrap(), "base");
            let opened = fx.registry.attach(&fx.workspace, PATH, "other", None).await;
            if dirty {
                assert!(matches!(opened, Err(AttachError::Task(_))));
                edit(&fx, &page, "later").await;
                assert_ne!(saved(&fx), before);
            } else {
                let other = opened.unwrap();
                assert_ne!(other.session.epoch(), carried.epoch);
                assert!(other.session.lock_state().image.renewal.is_none());
            }
            assert!(matches!(
                probe(&fx, PATH, &carried, 0, "base").await,
                Err(AttachError::MoveUnverified)
            ));
        }
    }

    #[tokio::test]
    async fn a_transient_read_failure_does_not_hold_a_carried_writer() {
        let (fx, _volume, carried) = cold("base");
        let page = probe(&fx, PATH, &carried, 0, "base").await.unwrap();
        edit(&fx, &page, "ours").await;
        let fault = move_hooks::fail_at(fx.workspace.root(), PATH, Point::ObserveOpen, 1);
        pass(&fx, &page).await;
        drop(fault);
        assert_eq!(fx.workspace.read_text(PATH).unwrap(), "base");
        assert!(!page.session.lock_state().continuity_held);
        pass(&fx, &page).await;
        assert_eq!(fx.workspace.read_text(PATH).unwrap(), "ours");
        assert_renewed(&fx, PATH, &carried);
    }

    #[tokio::test]
    async fn a_carried_flush_checks_the_previous_baseline_before_recording_an_intent() {
        for (raw, changed, checkpoint, token) in [
            ("a\n", true, true, true),
            ("a\r\n", true, true, true),
            ("a\r\n", true, false, true),
            ("a\r\n", false, false, true),
            ("a\r\n", false, true, true),
            ("a\n", false, true, false),
        ] {
            let (fx, _volume, carried) = cold(raw);
            let page = probe(&fx, PATH, &carried, 0, "a\n").await.unwrap();
            edit(&fx, &page, "t\n").await;
            let at = fx.root.path().join(PATH);
            let disk = if changed {
                raw.replace('a', "b")
            } else {
                raw.to_owned()
            };
            if changed {
                rewrite(&at, &disk, false);
                // The move has just vouched for the pre-seal external edit.
                carry(&fx, PATH, carried.epoch.clone());
            }
            {
                let mut st = page.session.lock_state();
                if !checkpoint {
                    st.image.checkpoint = None;
                    st.baseline.verbatim = false;
                }
                if !token {
                    st.flushed_mtime_ns = None;
                }
            }
            pass(&fx, &page).await;
            if changed || !token {
                assert_eq!(fs::read_to_string(&at).unwrap(), disk);
                let st = page.session.lock_state();
                assert!(!st.intent_outstanding);
                assert!(st.image.renewal.is_none());
            } else {
                assert_eq!(fs::read_to_string(&at).unwrap(), "t\n");
                assert_renewed(&fx, PATH, &carried);
            }
        }
    }
}

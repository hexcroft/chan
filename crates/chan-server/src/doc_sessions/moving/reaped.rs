use super::*;
use crate::path_gate::{FencedPaths, ParentGrant};
use chan_workspace::{FileNumber, Landed, LookedFile};
use tokio::time::{timeout_at, Instant};

/// The seed's number and raw checkpoint must agree on a new read. No
/// handle survives reap and a matching timestamp alone proves nothing.
#[derive(Clone, Debug)]
pub(in crate::path_gate::doc_sessions) struct Reaped {
    generation: u64,
    image: Image,
    number: FileNumber,
}

impl Reaped {
    pub(in crate::path_gate::doc_sessions) fn capture(
        session: &DocSession,
        st: &DocState,
        generation: u64,
    ) -> Option<Self> {
        let (id, number) = session.seed_number.as_ref()?;
        (st.image.version == 0
            && &st.image.id == id
            && matches!(st.session_state, SessionState::Clean)
            && !st.fold_owed
            && !st.continuity_held
            && st.image.checkpoint.as_ref()?.version == Some(0))
        .then(|| Self {
            generation,
            image: st.image.clone(),
            number: *number,
        })
    }

    fn prove(&self, workspace: &Workspace, path: &str) -> Option<LookedFile> {
        #[cfg(test)]
        job_holds::REAPED.run(workspace.root(), path);
        let seen = Landed::observe(workspace, path);
        let proof = self.image.checkpoint.as_ref()?;
        let actual = seen.evidence()?;
        if seen.number()? != self.number
            || actual.size() != proof.size
            || lower_hex(&actual.sha256()) != proof.sha256
        {
            return None;
        }
        seen.into_looked(workspace).ok()
    }

    fn install(
        self,
        workspace: &Workspace,
        index: &lineage::index::Index,
        path: &str,
        file: LookedFile,
        by: Instant,
    ) -> Result<(), ChanError> {
        let proof = self
            .image
            .checkpoint
            .as_ref()
            .ok_or_else(|| refused(path, "missing checkpoint"))?;
        if file.number() != Some(self.number)
            || file.stat().size != proof.size
            || lower_hex(&file.sha256()) != proof.sha256
        {
            return Err(refused(path, "the cached file changed"));
        }
        file.sync_as_read()?;
        #[cfg(not(unix))]
        {
            // The read-handle barrier is a no-op off Unix.
            let again = self
                .prove(workspace, path)
                .ok_or_else(|| refused(path, "the cached file changed"))?;
            drop(again);
        }
        if Instant::now() >= by {
            return Err(refused(path, "the cached read expired"));
        }
        lineage::Key::new(path)?.materialize(workspace.editor_sessions()?, index, path, self.image)
    }
}

impl DocRegistry {
    /// Hash one file at a time without the tree or path locks. A late
    /// read has no write authority and owns no pin. Each short re-entry
    /// verifies the claim and generation again before publishing.
    pub(in crate::path_gate) async fn materialize_reaped(
        &self,
        workspace: &Arc<Workspace>,
        paths: &[(String, String)],
        fenced: &FencedPaths,
        grant: &ParentGrant,
        cutoff: Instant,
    ) {
        let by = cutoff.min(Instant::now() + Duration::from_secs(2));
        for (path, _) in paths {
            if Instant::now() >= by {
                break;
            }
            let Some(pin) = fenced.claim().owner_pin(path) else {
                continue;
            };
            let Some(cached) = self.histories.take_reaped(path) else {
                continue;
            };
            if cached.generation != self.gate.generation() {
                continue;
            }
            let (ws, source) = (workspace.clone(), path.clone());
            let read = tokio::task::spawn_blocking(move || {
                let file = cached.prove(&ws, &source)?;
                Some((cached, file))
            });
            let Ok(Ok(Some((cached, file)))) = timeout_at(by, read).await else {
                continue;
            };
            if Instant::now() >= by {
                break;
            }
            let Ok(lease) = fenced
                .reenter_subset(Op::Move, vec![path.clone()], grant, Some(by))
                .await
            else {
                continue;
            };
            if lease.generation() != cached.generation || Instant::now() >= by {
                continue;
            }
            let (ws, path, index) = (workspace.clone(), path.clone(), self.histories.clone());
            let result = tokio::task::spawn_blocking(move || {
                let (_lease, _pin) = (lease, pin);
                cached.install(&ws, &index, &path, file, by)
            })
            .await;
            if let Ok(Err(error)) = result {
                tracing::debug!(%error, "reaped document history was not materialized");
            }
        }
    }
}

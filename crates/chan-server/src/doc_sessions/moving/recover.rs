//! During repair every editor remains private until all loaders and
//! claims have succeeded in one generation.

use super::*;
use crate::path_gate::moves::{filter::RepairPass, MoveTable};

impl DocRegistry {
    pub(in crate::path_gate) async fn stage_recoveries(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        pass: &RepairPass,
        table: &Arc<MoveTable>,
    ) -> Result<Vec<Arc<DocSession>>, ChanError> {
        let listed = workspace.clone();
        let paths = tokio::task::spawn_blocking(move || {
            recovery::list_for_repair(&listed, RecoveryKind::Document)
        })
        .await
        .map_err(|e| ChanError::Io(e.to_string()))??;
        let mut staged = Vec::new();
        for path in paths {
            if pass.coverage(&path).is_some() || self.get(&path).is_some() {
                continue;
            }
            let lease = self
                .gate
                .admit_repair(pass, vec![path.clone()])
                .await
                .map_err(|_| refused(&path, "document recovery is busy"))?;
            let pin = self
                .histories
                .try_pin(&path)
                .ok_or_else(|| refused(&path, "document history is busy"))?;
            let docs = self.clone();
            let ws = workspace.clone();
            let table = table.clone();
            let loaded = tokio::task::spawn_blocking(move || {
                let _lease = lease;
                docs.stage_record(&ws, &path, &table, pin)
            })
            .await
            .map_err(|e| ChanError::Io(e.to_string()))??;
            staged.extend(loaded);
        }
        Ok(staged)
    }

    fn stage_record(
        &self,
        ws: &Arc<Workspace>,
        path: &str,
        table: &MoveTable,
        pin: lineage::index::Pin,
    ) -> Result<Option<Arc<DocSession>>, ChanError> {
        let mut checked = match continuity::check_with(
            ws,
            path,
            |epoch| table.carried(path, epoch),
            Some((true, None)),
            true,
        ) {
            Ok(checked) => checked,
            Err(AttachError::MoveUnverified) => return Ok(None),
            Err(_) => return Err(refused(path, "cannot observe moved document")),
        };
        match load_pair(
            ws,
            path,
            Loader::Open(GoneFiles::Draft),
            &self.notices,
            &self.histories,
            &mut checked.file,
        ) {
            Loaded::NoPair { slot } if slot.reapable() => Ok(None),
            Loaded::Built(session, Settled::Clean)
                if session
                    .record_slot
                    .try_lock()
                    .is_ok_and(|slot| slot.reapable()) =>
            {
                Ok(None)
            }
            Loaded::Built(mut session, _) => {
                session.histories = self.histories.clone();
                session.history_pin = Mutex::new(Some(pin));
                session
                    .detached_at
                    .store(now_unix_millis(), Ordering::Relaxed);
                Ok(Some(Arc::new(*session)))
            }
            _ => Err(refused(path, "cannot load document recovery")),
        }
    }

    pub(in crate::path_gate) fn recovered(&self, staged: &[Arc<DocSession>]) {
        let _ = self.inventoried.set(());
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
    }

    /// The inventory charged this row without selecting its history. Read
    /// the selector after reproof, since the history may have moved on.
    pub(in crate::path_gate) fn refresh_recovered(
        &self,
        ws: &Arc<Workspace>,
        path: &str,
        claim: &Claim,
    ) -> Result<Option<Arc<DocSession>>, ChanError> {
        let image = match continuity::select_carried(ws, path) {
            Ok(image) => image,
            Err(AttachError::MoveUnverified) => return Ok(None),
            Err(_) => return Err(refused(path, "cannot select a recovered document")),
        };
        self.histories
            .select_epoch(path, image.as_ref().map(|i| i.id.as_str()));
        if self.get(path).is_some() {
            return Ok(None);
        }
        let pin = claim
            .pin_for_refresh(path)
            .ok_or_else(|| refused(path, "history pin unavailable"))?;
        self.stage_record(ws, path, &self.gate.moves, pin)
    }
}

//! Prove a held document or drawing without opening an editor. The
//! authority may be split across the move's store legs.

use super::*;
use chan_workspace::{HeldDraft, HeldMove, PartKind, RecoveredDraft, RecoveredPayload, SourceKind};
use sha2::{Digest, Sha256};

impl DocRegistry {
    pub(in crate::path_gate) fn advance_held_path(
        &self,
        ws: &Arc<Workspace>,
        held: &HeldMove,
        path: &str,
    ) -> Result<HeldMove, ChanError> {
        advance(ws, held, path, |notice| {
            self.keep_notices(vec![KeptNotice::of(notice)])
        })
    }
}

fn advance(
    ws: &Arc<Workspace>,
    held: &HeldMove,
    path: &str,
    tell: impl FnOnce(RecoveryNotice),
) -> Result<HeldMove, ChanError> {
    let store = ws.move_store()?;
    let Some((kind, text)) = authority(ws, held, path)? else {
        return store.advance_held(held, path, None).into_result();
    };
    let (name, primary, id) = match recovery::keep_draft_proven(ws, kind, path, &text) {
        KeptDraft::Proven { name, primary, id } => (name, primary, id),
        KeptDraft::Exhausted { base } => return Err(ChanError::PathAlreadyExists(base)),
        KeptDraft::Failed(error) | KeptDraft::Unproven { error, .. } => return Err(error),
    };
    tell(RecoveryNotice::Draft {
        path: path.to_owned(),
        draft: name.clone(),
        draft_id: id.clone(),
        cause: DraftCause::Recovery,
    });
    // An editor can take the draft as soon as the announcement goes out.
    // Never wait for its pins while holding a move's recovery admission.
    let _guard = ws
        .try_begin_draft_lifecycle(&name, &id)?
        .ok_or_else(|| refused(path, "the recovered draft is busy"))?;
    let payload = RecoveredPayload::Text {
        primary_leaf: &primary,
        content: &text,
    };
    match ws.reprove_recovered_draft(&name, &id, payload)? {
        RecoveredDraft::Proven { id: now } if now == id => {}
        RecoveredDraft::Proven { .. } => return Err(refused(path, "the recovered draft changed")),
        RecoveredDraft::Unproven { error, .. } => return Err(error),
    }
    let proof = HeldDraft {
        name,
        id,
        len: text.len() as u64,
        sha256: Sha256::digest(text.as_bytes()).into(),
    };
    store.advance_held(held, path, Some(proof)).into_result()
}

/// Validate the immutable base, the history it selects, and only then
/// its journal suffix. A tail is a cache. Verify its manifest hash but
/// start the replay at the record's own version and text.
fn authority(
    ws: &Workspace,
    held: &HeldMove,
    path: &str,
) -> Result<Option<(RecoveryKind, String)>, ChanError> {
    let store = ws.editor_sessions()?;
    let read = |kind| held.read_part(store, path, kind);
    let invalid = || refused(path, "the held parts do not prove one editor authority");
    let (editor, state) = held.open().source(path).ok_or_else(invalid)?;
    let (kind, part, other) = match editor {
        SourceKind::Document => (RecoveryKind::Document, PartKind::Document, PartKind::Scene),
        SourceKind::Drawing => (RecoveryKind::Scene, PartKind::Scene, PartKind::Document),
    };
    if read(other)?.is_some() {
        return Err(invalid());
    }
    let record = match read(part)? {
        Some((_, bytes)) => {
            let record: RecoveryRecord = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            record.validate_identity(kind, path)?;
            match (&record.lifecycle, state) {
                (RecoveryState::Dirty, SourceState::Dirty)
                | (RecoveryState::Conflicted { .. }, SourceState::Conflicted) => {}
                _ => return Err(invalid()),
            }
            Some(record)
        }
        None if state == SourceState::Clean => None,
        None => return Err(invalid()),
    };
    let tail = read(PartKind::Tail)?.is_some();
    let history = read(PartKind::Lineage)?;
    let journal = read(PartKind::Journal)?;
    if kind == RecoveryKind::Scene {
        if tail || history.is_some() || journal.is_some() {
            return Err(invalid());
        }
        let record = crate::path_gate::scene_sessions::usable_scene_record(
            path,
            record.ok_or_else(invalid)?,
        )
        .map_err(ChanError::Io)?;
        return Ok(Some((kind, record.authority.content)));
    }
    let epoch = held
        .open()
        .lineages()
        .find(|(from, _, _)| *from == path)
        .map(|(_, epoch, _)| epoch);
    let mut image = match (history, epoch) {
        (Some((name, _)), Some(epoch)) => {
            let key = lineage::Key {
                record: name,
                tail: String::new(),
            };
            let selector = match &record {
                Some(record) => lineage::Selector::Pair {
                    journal: record.journal.as_deref(),
                    version: record.authority.version,
                },
                None => lineage::Selector::Clean,
            };
            let image = key.read(store)?.select(selector).ok_or_else(invalid)?;
            if image.id != epoch {
                return Err(invalid());
            }
            Some(image)
        }
        (None, None) if record.is_some() && !tail => None,
        _ => return Err(invalid()),
    };
    let Some(mut record) = record else {
        if journal.is_some() {
            return Err(invalid());
        }
        return Ok(None);
    };
    record.authority.content = normalize_lf(record.authority.content);
    if let Some((_, bytes)) = journal {
        if bytes.len() > chan_workspace::journal_frames::FILE_LIMIT {
            return Err(invalid());
        }
        let text = &record.authority.content;
        let view = journal::RecordView {
            journal: record.journal.as_deref(),
            version: record.authority.version,
            text,
            len16: changes::utf16_len(text),
            write_budget: record.authority.write_budget,
            conflicted: state == SourceState::Conflicted,
            intent: record.intent.as_ref(),
        };
        let journal::Judgement::Replayed(mut head) = journal::judge(&bytes, Some(&view)) else {
            return Err(invalid());
        };
        if head.damaged_after {
            return Err(invalid());
        }
        if let Some(image) = &mut image {
            Tail::new(image.version, text)
                .replay(image, std::mem::take(&mut head.suffix))
                .map_err(|why| refused(path, why))?;
        }
        record = replayed_over(record, Some(head));
    }
    Ok(Some((kind, record.authority.content)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_gate::doc_sessions::tests::fixture;
    use chan_workspace::{move_hooks, HeldPhase, MoveClass};
    use std::fs;

    #[test]
    fn a_held_document_reproves_the_announced_draft_before_any_retirement() {
        let fx = fixture(&[("a.md", "base")]);
        let ws = &fx.workspace;
        let _volume = move_hooks::volume(ws.root());
        // A recovery record from before histories still holds unsaved text.
        let record = RecoveryRecord::new(
            RecoveryKind::Document,
            "a.md".into(),
            RecoveryAuthority {
                content: "edited".into(),
                version: 2,
                write_budget: 4096,
                flushed_mtime_ns: None,
            },
            RecoveryBaseline {
                content: "base".into(),
                content_hash: content_hash("base"),
                mtime_ns: None,
                authority_version: 1,
            },
            RecoveryState::Dirty,
        );
        recovery::store(ws, &record).unwrap();
        let class = MoveClass::classify(ws, "a.md", "b.md").unwrap();
        let rename = ws.plan_rename("a.md", "b.md", None, &|| false).unwrap();
        let plan = ws.plan_move(&class, &rename).unwrap();
        let manifest = fx
            .registry
            .move_manifest(ws, &[("a.md".into(), "b.md".into())], &[], vec![], false)
            .unwrap();
        let sources = plan.read_sources(ws, manifest).unwrap();
        let sealed = plan.seal(ws, sources);
        assert!(sealed.is_ok());
        drop(sealed);
        fs::remove_file(ws.root().join("a.md")).unwrap();
        let replay = || ws.replay_moves().unwrap().held.pop().unwrap();
        let held = replay();
        // The installation may have copied a relocated record before
        // losing the namespace. Both copies must prove the same bytes.
        let mut relocated = record;
        relocated.path = "b.md".into();
        recovery::store(ws, &relocated).unwrap();
        let target = ws
            .editor_sessions()
            .unwrap()
            .root()
            .join(recovery::recovery_path(RecoveryKind::Document, "b.md").unwrap());
        let pending = || {
            assert_eq!(replay().paths()[0].phase, HeldPhase::Pending);
            assert!(held
                .read_part(ws.editor_sessions().unwrap(), "a.md", PartKind::Document)
                .unwrap()
                .is_some());
        };
        let mut pin = None;
        assert!(advance(ws, &held, "a.md", |notice| {
            let RecoveryNotice::Draft {
                draft, draft_id, ..
            } = notice
            else {
                panic!("no draft")
            };
            pin = Some(ws.pin_draft(&draft, &draft_id).unwrap());
        })
        .is_err());
        pending();
        drop(pin);
        assert!(advance(ws, &held, "a.md", |notice| {
            let RecoveryNotice::Draft { draft, .. } = notice else {
                panic!("no draft")
            };
            fs::write(ws.drafts_dir().join(draft).join("draft.md"), "swapped").unwrap();
        })
        .is_err());
        pending();
        assert!(advance(ws, &held, "a.md", |notice| {
            let RecoveryNotice::Draft {
                draft, draft_id, ..
            } = notice
            else {
                panic!("no draft")
            };
            ws.discard_draft(&draft).unwrap();
            assert_ne!(
                ws.create_draft(&draft, "draft.md", "edited").unwrap(),
                draft_id
            );
        })
        .is_err());
        pending();
        let retiring = fx.registry.advance_held_path(ws, &held, "a.md").unwrap();
        assert_eq!(retiring, replay());
        let path = &retiring.paths()[0];
        assert_eq!(path.phase, HeldPhase::Retiring);
        let proof = path.draft.as_ref().unwrap();
        assert_eq!(proof.len, 6);
        assert_eq!(proof.sha256, <[u8; 32]>::from(Sha256::digest(b"edited")));
        let record = ws
            .editor_sessions()
            .unwrap()
            .root()
            .join(recovery::recovery_path(RecoveryKind::Document, "a.md").unwrap());
        let original = fs::read(&record).unwrap();
        fs::write(&record, b"replacement").unwrap();
        let store = ws.move_store().unwrap();
        assert!(store.retire_parts(&retiring, "a.md").is_err());
        assert_eq!(fs::read(&record).unwrap(), b"replacement");
        assert!(!target.exists());
        assert_eq!(retiring, replay());
        fs::write(&record, original).unwrap();
        store.retire_parts(&replay(), "a.md").unwrap();
        assert!(!record.exists());
        store.retire_parts(&replay(), "a.md").unwrap();
        let released = store.release_path(&retiring, "a.md").into_result().unwrap();
        assert_eq!(released.paths()[0].phase, HeldPhase::Released);
        fs::write(&record, b"reused").unwrap();
        assert!(store.retire_parts(&retiring, "a.md").is_err());
        assert_eq!(fs::read(&record).unwrap(), b"reused");
        let retry = chan_workspace::MoveReplay::retry(ws, released.intent_id()).unwrap();
        assert_eq!(retry.held, [released]);
        let startup = ws.replay_moves().unwrap();
        assert!(startup.held.is_empty());
        assert!(startup.pending.is_empty());
        assert!(startup.unreadable.is_empty());
        assert_eq!(fs::read(&record).unwrap(), b"reused");
    }
}

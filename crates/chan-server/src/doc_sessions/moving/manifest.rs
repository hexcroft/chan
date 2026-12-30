//! Read immutable move inputs without running the ordinary loader. It can
//! adopt a disk edit, discard a journal, or replace a damaged selector.

use chan_workspace::sidecar_store::{StrictRead, RECOVERY_RECORDS};
use chan_workspace::{
    MoveAlias, MoveIntent, MoveManifest, MoveSource, MovedLineage, MovedPart, PartKind,
    SidecarStore, SourceKind,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

use super::*;
use recovery::{Beside, Pair};

/// A complete census of the store names below the source, including
/// recovery records that have no index entry. Each name must be consumed
/// by one part. A root can be a file or a folder in each separate tree.
#[derive(Default)]
struct Census {
    paths: BTreeMap<String, String>,
    files: BTreeSet<String>,
    manifest: MoveManifest,
}

fn history_root(path: &str, folder: bool) -> Result<String, ChanError> {
    let key = lineage::Key::new(path)?;
    let dir = key
        .record
        .strip_suffix("/record")
        .expect("history record name");
    if folder {
        let (base, leaf) = dir.rsplit_once("/f/").expect("history leaf");
        Ok(format!("{base}/d/{leaf}"))
    } else {
        Ok(dir.to_owned())
    }
}

impl Census {
    fn read(
        store: &SidecarStore,
        paths: &[(String, String)],
        folder: bool,
        case_only: bool,
    ) -> Result<Self, ChanError> {
        let mut census = Self {
            paths: paths.iter().cloned().collect(),
            ..Self::default()
        };
        let Some((src, dst)) = paths.iter().min_by_key(|(from, _)| from.len()) else {
            return Ok(census);
        };
        for directory in [true, false] {
            let from = history_root(src, directory)?;
            let to = history_root(dst, directory)?;
            let files = store.files_for_move(&from)?;
            if !files.is_empty() && directory != folder {
                return Err(refused(
                    src,
                    "a history has the wrong file or directory encoding",
                ));
            }
            let alias = store.aliases(&to)?;
            if alias {
                if !case_only || store.aliases(&from)? {
                    return Err(refused(src, "unexpected history alias"));
                }
                census.manifest.lineage_tmp |= !files.is_empty();
            } else if !store.files_for_move(&to)?.is_empty() {
                return Err(ChanError::PathAlreadyExists(dst.clone()));
            }
            census.files.extend(files);
        }

        for (kind, tree) in [
            (RecoveryKind::Document, "documents"),
            (RecoveryKind::Scene, "scenes"),
        ] {
            let dir = format!("{RECOVERY_RECORDS}/{tree}");
            let from = format!("{dir}/{src}");
            let to = format!("{dir}/{dst}");
            let below = store.files_for_move(&from)?;
            if !below.is_empty() && !folder {
                return Err(refused(src, "a file has recovery records below it"));
            }
            if !census.alias(store, from, to.clone(), case_only, !below.is_empty())?
                && !store.files_for_move(&to)?.is_empty()
            {
                return Err(ChanError::PathAlreadyExists(dst.clone()));
            }
            for file in below {
                let path = recovery::recorded_path(&dir, &file)
                    .or_else(|| {
                        (kind == RecoveryKind::Document)
                            .then(|| recovery::journaled_path(&dir, &file))
                            .flatten()
                    })
                    .ok_or_else(|| refused(&file, "unexpected recovery entry"))?;
                let target = format!("{dst}{}", &path[src.len()..]);
                census.paths.insert(path, target);
                census.files.insert(file);
            }
            let mut names = vec![(
                recovery::recovery_path(kind, src)?,
                recovery::recovery_path(kind, dst)?,
            )];
            if kind == RecoveryKind::Document {
                names.push((recovery::journal_path(src)?, recovery::journal_path(dst)?));
            }
            for (from, to) in names {
                let present = match store.read_strict(&from, 0)? {
                    StrictRead::Absent => false,
                    StrictRead::Bytes(_) | StrictRead::OverBound { .. } if !folder => true,
                    _ => return Err(refused(&from, "unexpected recovery entry")),
                };
                if !census.alias(store, from.clone(), to.clone(), case_only, present)?
                    && !matches!(store.read_strict(&to, 0)?, StrictRead::Absent)
                {
                    return Err(ChanError::PathAlreadyExists(dst.clone()));
                }
                if present {
                    census.files.insert(from);
                }
            }
        }
        census.manifest.aliases.sort_by(|a, b| {
            let depth = |name: &str| name.bytes().filter(|c| *c == b'/').count();
            (depth(&a.from), &a.from).cmp(&(depth(&b.from), &b.from))
        });
        Ok(census)
    }

    fn alias(
        &mut self,
        store: &SidecarStore,
        from: String,
        to: String,
        case_only: bool,
        present: bool,
    ) -> Result<bool, ChanError> {
        if !store.aliases(&to)? {
            return Ok(false);
        }
        if !case_only || store.aliases(&from)? {
            return Err(refused(&to, "unexpected recovery alias"));
        }
        if present {
            self.manifest.aliases.push(MoveAlias { from, to });
        }
        Ok(true)
    }

    fn part(
        &mut self,
        store: &SidecarStore,
        path: &str,
        new_path: &str,
        rel: String,
        part: PartKind,
    ) -> Result<Option<SourceState>, ChanError> {
        if !self.files.remove(&rel) {
            return Ok(None);
        }
        let limit = chan_workspace::workspace::RECOVERY_RECORD_LIMIT;
        let StrictRead::Bytes(bytes) = store.read_strict(&rel, limit)? else {
            return Err(refused(&rel, "the part was not readable"));
        };
        let before = digest(&bytes);
        let (after, old_token, state) = if matches!(part, PartKind::Document | PartKind::Scene) {
            let kind = if part == PartKind::Document {
                RecoveryKind::Document
            } else {
                RecoveryKind::Scene
            };
            let (next, token, state) = relocate(&bytes, kind, path, new_path)?;
            (digest(&next), Some(token), Some(state))
        } else {
            (before, None, None)
        };
        self.manifest.files.push(MovedPart {
            path: path.to_owned(),
            new_path: new_path.to_owned(),
            part,
            before,
            after,
            old_token,
        });
        Ok(state)
    }
}

fn digest(bytes: &[u8]) -> ([u8; 32], u64) {
    (Sha256::digest(bytes).into(), bytes.len() as u64)
}

fn source_state(record: &RecoveryRecord) -> Result<SourceState, ChanError> {
    match record.lifecycle {
        RecoveryState::Dirty => Ok(SourceState::Dirty),
        RecoveryState::Conflicted { .. } => Ok(SourceState::Conflicted),
        _ => Err(refused(
            &record.path,
            "a settled record still needs retirement",
        )),
    }
}

/// A recovery record may use a noncanonical escape in its path. Keep
/// the quoted token for an exact inverse, and all other bytes verbatim.
fn relocate(
    bytes: &[u8],
    kind: RecoveryKind,
    from: &str,
    to: &str,
) -> Result<(Vec<u8>, String, SourceState), ChanError> {
    let invalid = || refused(from, "invalid recovery path token");
    let record: RecoveryRecord = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    record.validate_identity(kind, from)?;
    let state = source_state(&record)?;
    drop(record);
    const KEY: &[u8] = b"\"path\":";
    let start = bytes
        .windows(KEY.len())
        .position(|s| s == KEY)
        .ok_or_else(invalid)?
        + KEY.len();
    let mut input = serde_json::Deserializer::from_slice(&bytes[start..]).into_iter::<String>();
    if input.next().transpose().map_err(|_| invalid())?.as_deref() != Some(from) {
        return Err(invalid());
    }
    let end = start + input.byte_offset();
    let token = std::str::from_utf8(&bytes[start..end]).map_err(|_| invalid())?;
    let next = serde_json::to_vec(to).map_err(|_| invalid())?;
    let mut changed = Vec::with_capacity(bytes.len() + next.len());
    changed.extend_from_slice(&bytes[..start]);
    changed.extend_from_slice(&next);
    changed.extend_from_slice(&bytes[end..]);
    let record: RecoveryRecord = serde_json::from_slice(&changed).map_err(|_| invalid())?;
    record.validate_identity(kind, to)?;
    if changed.len() as u64 > recovery::record_budget(record.authority.write_budget)
        || kind == RecoveryKind::Document && !recovery::fits(&record)
    {
        return Err(refused(to, "the relocated record exceeds its budget"));
    }
    Ok((changed, token.to_owned(), state))
}

struct StoredDoc {
    history: Option<lineage::History>,
    record: Option<RecoveryRecord>,
    journal: bool,
}

impl StoredDoc {
    /// The pair's base selects the image. Only then can the verified
    /// suffix advance that image and its receipt history.
    fn read(store: &SidecarStore, path: &str) -> Result<Self, ChanError> {
        let (record, mut head) = match recovery::read_pair_in(store, path)? {
            Pair::Nothing => (None, None),
            Pair::Record {
                record,
                journal: Beside::None,
            } => (Some(*record), None),
            Pair::Record {
                record,
                journal: Beside::Replayed(head),
            } if !head.damaged_after => (Some(*record), Some(head)),
            Pair::Unreadable { error, .. } | Pair::Unusable(error) => return Err(error),
            _ => return Err(refused(path, "the recovery pair is unsettled")),
        };
        let selector = match &record {
            None => lineage::Selector::Clean,
            Some(record) => {
                source_state(record)?;
                lineage::Selector::Pair {
                    journal: record.journal.as_deref(),
                    version: record.authority.version,
                }
            }
        };
        let key = lineage::Key::new(path)?;
        let metadata = key.read(store)?;
        if matches!(metadata, lineage::Metadata::Damaged) {
            return Err(refused(path, "damaged history"));
        }
        let history = if let Some(mut image) = metadata.select(selector) {
            let mut tail = match &record {
                Some(record) => key.load_tail(
                    store,
                    &image,
                    &normalize_lf(record.authority.content.clone()),
                ),
                None => Tail::new(image.version, ""),
            };
            if let Some(replayed) = &mut head {
                tail.replay(&mut image, std::mem::take(&mut replayed.suffix))
                    .map_err(|why| refused(path, why))?;
            }
            Some(lineage::History { image, tail })
        } else {
            None
        };
        let journal = head.is_some();
        let record = record.map(|record| replayed_over(record, head));
        Ok(Self {
            history,
            record,
            journal,
        })
    }
}

impl DocRegistry {
    /// Assemble one bounded part at a time on the blocking pool, outside
    /// any admission. The batch's prefix claims still own both trees.
    pub(in crate::path_gate) fn move_manifest(
        &self,
        workspace: &Workspace,
        paths: &[(String, String)],
        live: &[DocCarry],
        scenes: Vec<MoveSource>,
        case_only: bool,
    ) -> Result<MoveManifest, ChanError> {
        let Some((source, _)) = paths.iter().min_by_key(|(from, _)| from.len()) else {
            if live.is_empty() && scenes.is_empty() {
                return Ok(MoveManifest::default());
            }
            return Err(refused("", "the move has no source"));
        };
        let folder = matches!(
            workspace.classify_workspace_path(source)?,
            WorkspacePath::Directory(_)
        );
        let store = workspace.editor_sessions()?;
        let mut census = Census::read(store, paths, folder, case_only)?;
        let mut live: HashMap<_, _> = live.iter().map(|doc| (doc.path(), doc)).collect();
        let mut drawings: HashMap<_, _> = scenes
            .into_iter()
            .map(|source| (source.path.clone(), source))
            .collect();
        for (path, new_path) in std::mem::take(&mut census.paths) {
            let carry = live.remove(path.as_str());
            let drawing = drawings.remove(&path);
            let key = lineage::Key::new(&path)?;
            let doc = recovery::recovery_path(RecoveryKind::Document, &path)?;
            let scene = recovery::recovery_path(RecoveryKind::Scene, &path)?;
            if self.histories.unsettled(&path)
                || self.histories.retiring(&path)
                || self.histories.damaged(&path)
                || recovery::marked(workspace, &path)
            {
                return Err(refused(&path, "the history is unsettled"));
            }
            let journal = recovery::journal_path(&path)?;
            let has_doc = carry.is_some()
                || [&key.record, &key.tail, &doc, &journal]
                    .into_iter()
                    .any(|name| census.files.contains(name));
            if drawing.is_some() || census.files.contains(&scene) {
                if has_doc {
                    return Err(refused(&path, "two editors name one file"));
                }
                let recorded = census.part(store, &path, &new_path, scene, PartKind::Scene)?;
                let source = drawing.unwrap_or_else(|| MoveSource {
                    path: path.clone(),
                    new_path: new_path.clone(),
                    kind: SourceKind::Drawing,
                    state: recorded.unwrap_or(SourceState::Clean),
                    vouched: None,
                });
                if source.state != recorded.unwrap_or(SourceState::Clean)
                    || source.new_path != new_path
                {
                    return Err(refused(&path, "the drawing checkpoint changed"));
                }
                census.manifest.sources.push(source);
                continue;
            }
            if !has_doc {
                continue;
            }
            let disk = StoredDoc::read(store, &path)?;
            let state = disk
                .record
                .as_ref()
                .map(source_state)
                .transpose()?
                .unwrap_or(SourceState::Clean);
            let image = disk.history.as_ref().map(|h| &h.image);
            if let Some(carry) = carry {
                if image.is_none_or(|i| {
                    i.id != carry.history.image.id || i.version != carry.history.image.version
                }) || carry.source_state() != state
                    || carry.new_path != new_path
                    || disk
                        .record
                        .as_ref()
                        .is_some_and(|r| r.authority.content != carry.text)
                {
                    return Err(refused(
                        &path,
                        "the pair no longer proves the captured head",
                    ));
                }
            }
            let image = carry.map(|doc| &doc.history.image).or(image);
            if let Some(image) = image {
                census.manifest.lineages.push(MovedLineage {
                    path: path.clone(),
                    epoch: image.id.clone(),
                    new_path: new_path.clone(),
                });
            }
            if image.is_some() || disk.record.is_some() {
                let vouched = image.and_then(|image| {
                    self.histories
                        .carried(&path, Some(&image.id))
                        .map(|prior| image.vouched(&prior))
                });
                census.manifest.sources.push(MoveSource {
                    path: path.clone(),
                    new_path: new_path.clone(),
                    kind: SourceKind::Document,
                    state,
                    vouched,
                });
            }
            for (name, kind) in [
                (key.record, PartKind::Lineage),
                (key.tail, PartKind::Tail),
                (doc, PartKind::Document),
                (journal, PartKind::Journal),
            ] {
                census.part(store, &path, &new_path, name, kind)?;
            }
        }
        if !live.is_empty() || !drawings.is_empty() || !census.files.is_empty() {
            return Err(refused(source, "the move inventory is incomplete"));
        }
        Ok(census.manifest)
    }

    /// The installed selector supplies the same version after a restart.
    /// No read of the user's destination file can establish this proof.
    pub(in crate::path_gate) fn move_versions(
        &self,
        workspace: &Workspace,
        intent: &MoveIntent,
    ) -> Result<HashMap<String, Option<u64>>, ChanError> {
        let sources: HashMap<_, _> = intent
            .sources()
            .map(|(from, _, proof)| (from, proof))
            .collect();
        let mut versions = HashMap::new();
        for (from, epoch, to) in intent.lineages() {
            let proof = sources
                .get(from)
                .and_then(Option::as_ref)
                .ok_or_else(|| refused(from, "the source evidence is missing"))?;
            let doc = StoredDoc::read(workspace.editor_sessions()?, to)?;
            let history = doc
                .history
                .filter(|h| h.image.id == epoch)
                .ok_or_else(|| refused(to, "the installed history changed"))?;
            let image = history.image;
            let version = image
                .checkpoint
                .as_ref()
                .filter(|cp| {
                    cp.version == Some(image.version)
                        && cp.size == proof.size()
                        && cp.sha256 == lower_hex(&proof.sha256())
                })
                .and_then(|cp| cp.version);
            versions.insert(from.to_owned(), version);
        }
        Ok(versions)
    }

    /// Rebuild an outstanding pair without letting a loader fold the
    /// destination or retire its record before Done.
    pub(in crate::path_gate) fn stage_cold_doc(
        &self,
        workspace: &Workspace,
        path: &str,
        relation: Relation,
        claim: &Claim,
    ) -> Result<Option<Arc<DocSession>>, ChanError> {
        let doc = StoredDoc::read(workspace.editor_sessions()?, path)?;
        let Some(record) = doc.record else {
            return Ok(None);
        };
        let mut slot = RecordSlot::loaded(&record, doc.journal).guard_standing(&record);
        if !doc.journal {
            slot.journal = SlotJournal::None { owed: false };
        }
        let protected = record.intent.as_ref().is_some_and(journal::Intent::is_held);
        let (mut session, _) =
            DocSession::settle_recovery(path, None, None, record, IntentAtLoad::Unlooked)
                .map_err(ChanError::Io)?;
        let st = session.state.get_mut().unwrap_or_else(|e| e.into_inner());
        if let Some(history) = doc.history {
            st.image = history.image;
            st.tail = history.tail;
        } else {
            st.recovery_pending = true;
        }
        st.protected = protected;
        st.continuity_held = relation == Relation::Contradicted;
        session.set_record_slot(slot);
        self.stage(session, claim).map(Some)
    }
}

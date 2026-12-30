//! Installation after publication. A failed barrier retains the cursor
//! and its live owner, so retrying a proof cannot issue a second rename.

use std::collections::HashMap;
use std::sync::Arc;

use chan_workspace::{
    ChanError, DoneMapping, Landed, MoveIntent, PublishedMove, Relation, Workspace,
};
use tokio::time::Instant;

use crate::path_gate::{
    doc_sessions::{DocCarry, DocSession},
    scene_sessions::{SceneCarry, SceneSession},
    FencedPaths, Lease, Op, ParentGrant, TenantWorkspace,
};

pub(in crate::path_gate) fn busy() -> ChanError {
    ChanError::Cancelled
}

pub(in crate::path_gate) struct Item<'a> {
    pub tenant: &'a TenantWorkspace,
    pub ws: &'a Arc<Workspace>,
    pub fenced: &'a Arc<FencedPaths>,
    pub grant: &'a ParentGrant,
    pub op: Op,
    pub cutoff: Option<Instant>,
}

impl Item<'_> {
    pub async fn share(&self, keys: Vec<String>) -> Result<Lease, ChanError> {
        self.fenced
            .reenter_subset(self.op, keys, self.grant, self.cutoff)
            .await
            .map_err(|_| busy())
    }

    pub async fn transition(&self) -> Result<Lease, ChanError> {
        self.share(self.grant.keys()).await
    }
}

#[derive(Default)]
pub(in crate::path_gate) struct Carries {
    pub documents: Vec<DocCarry>,
    pub drawings: Vec<SceneCarry>,
}

impl Carries {
    /// Called only with the source proved intact. Keep the original
    /// baseline and any previous binding, even on a second rename.
    pub fn restore(&self, tenant: &TenantWorkspace, fenced: &FencedPaths) -> Result<(), ChanError> {
        let mut staged = Staged::default();
        for doc in &self.documents {
            staged
                .docs
                .push(tenant.docs.stage_doc(doc, None, fenced.claim())?);
        }
        staged.insert_docs(tenant)?;
        if let Err(error) = tenant.scenes.abort_scenes(&self.drawings) {
            staged.undo_docs(tenant);
            return Err(error);
        }
        Ok(())
    }
}

#[derive(Default)]
struct Staged {
    docs: Vec<Arc<DocSession>>,
    scenes: Vec<Arc<SceneSession>>,
    cold_scenes: Vec<Arc<SceneSession>>,
}

impl Staged {
    fn insert_docs(&self, tenant: &TenantWorkspace) -> Result<(), ChanError> {
        for session in &self.docs {
            if let Err(error) = tenant.docs.register_doc(session) {
                self.undo_docs(tenant);
                return Err(error);
            }
        }
        Ok(())
    }

    fn undo_docs(&self, tenant: &TenantWorkspace) {
        for session in &self.docs {
            tenant.docs.unwind_doc(session);
        }
    }

    fn insert(&self, tenant: &TenantWorkspace, carries: &Carries) -> Result<(), ChanError> {
        self.insert_docs(tenant)?;
        if let Err(error) = tenant.scenes.register_staged(&self.cold_scenes) {
            self.undo_docs(tenant);
            return Err(error);
        }
        for (index, (carry, staged)) in carries.drawings.iter().zip(&self.scenes).enumerate() {
            if let Err(error) = tenant.scenes.commit_scene(carry, staged.clone()) {
                self.undo_docs(tenant);
                tenant.scenes.unwind_staged(&self.cold_scenes);
                for (previous, scene) in carries.drawings.iter().zip(&self.scenes).take(index) {
                    tenant.scenes.unwind_scene(previous, scene);
                }
                return Err(error);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Installation {
    relations: Option<HashMap<String, Relation>>,
    staged: Option<Staged>,
    done: Option<DoneMapping>,
}

pub(in crate::path_gate) struct Landing {
    published: Option<PublishedMove>,
    carries: Arc<Carries>,
    installed: Installation,
    root_pending: bool,
}

impl Landing {
    pub fn new(published: PublishedMove, carries: Carries, root_pending: bool) -> Self {
        Self {
            published: Some(published),
            carries: Arc::new(carries),
            installed: Installation::default(),
            root_pending,
        }
    }

    pub fn intent(&self) -> &MoveIntent {
        self.published
            .as_ref()
            .expect("the cursor is back from the pool")
            .intent()
    }

    // Each job returns the cursor even on a negative or uncertain storage
    // answer. A failed task itself must be recovered from the store.
    async fn work<T: Send + 'static>(
        &mut self,
        ws: &Arc<Workspace>,
        job: impl FnOnce(&mut PublishedMove, &Workspace) -> Result<T, ChanError> + Send + 'static,
    ) -> Result<T, ChanError> {
        let mut cursor = self.published.take().ok_or_else(busy)?;
        let ws = ws.clone();
        let (cursor, result) = tokio::task::spawn_blocking(move || {
            let result = job(&mut cursor, &ws);
            (cursor, result)
        })
        .await
        .map_err(|error| ChanError::Io(format!("installing a move: {error}")))?;
        self.published = Some(cursor);
        result
    }

    async fn install_parts(&mut self, item: &Item<'_>) -> Result<(), ChanError> {
        while let Some(part) = self
            .work(item.ws, |cursor, ws| {
                cursor.verified_parts(ws).next_part().transpose()
            })
            .await?
        {
            let keys = if part.kind().is_some() {
                vec![part.path().to_owned(), part.new_path().to_owned()]
            } else {
                // A directory alias names a store path, never a user key.
                item.grant.keys()
            };
            let lease = item.share(keys).await?;
            self.work(item.ws, move |cursor, ws| {
                let _lease = lease;
                cursor.verified_parts(ws).install(part).into_result()
            })
            .await?;
        }
        let docs = item.tenant.docs.clone();
        let versions = self
            .work(item.ws, move |cursor, ws| {
                docs.move_versions(ws, cursor.intent())
            })
            .await?;
        let lease = item.transition().await?;
        let relations = self
            .work(item.ws, move |cursor, ws| {
                let _lease = lease;
                cursor.mark_installed(ws, &versions).into_result()
            })
            .await?;
        self.installed.relations = Some(relations.into_iter().collect());
        Ok(())
    }

    async fn stage(&mut self, item: &Item<'_>) -> Result<Staged, ChanError> {
        let relations = self.installed.relations.as_ref().ok_or_else(busy)?.clone();
        let fenced = item.fenced.clone();
        let tenant = item.tenant.clone();
        let carries = self.carries.clone();
        let lease = item.transition().await?;
        self.work(item.ws, move |cursor, ws| {
            let _lease = lease;
            let mut staged = Staged::default();
            let claim = fenced.claim();
            let docs: HashMap<_, _> = carries
                .documents
                .iter()
                .map(|doc| (doc.path(), doc))
                .collect();
            let live_drawings: std::collections::HashSet<_> =
                carries.drawings.iter().map(SceneCarry::path).collect();
            let mut evidence = HashMap::new();
            for (from, to, image) in cursor.intent().sources() {
                let relation = *relations.get(from).ok_or_else(busy)?;
                let image = image.ok_or_else(busy)?;
                let (kind, state) = cursor.intent().source(from).ok_or_else(busy)?;
                if kind == chan_workspace::SourceKind::Drawing {
                    if state != chan_workspace::SourceState::Clean && !live_drawings.contains(from)
                    {
                        let scene = tenant
                            .scenes
                            .stage_cold_scene(ws, to, &image, relation)?
                            .ok_or_else(busy)?;
                        staged.cold_scenes.push(scene);
                    }
                } else if let Some(carry) = docs.get(from) {
                    if carry.new_path() != to {
                        return Err(busy());
                    }
                    staged
                        .docs
                        .push(tenant.docs.stage_doc(carry, Some(relation), claim)?);
                } else if let Some(doc) = tenant.docs.stage_cold_doc(ws, to, relation, claim)? {
                    staged.docs.push(doc);
                }
                evidence.insert(from, (to, image, relation));
            }
            if docs.keys().any(|path| !evidence.contains_key(path)) {
                return Err(busy());
            }
            for drawing in &carries.drawings {
                let (to, landed, relation): &(&str, Landed, Relation) =
                    evidence.get(drawing.path()).ok_or_else(busy)?;
                if *to != drawing.destination() {
                    return Err(busy());
                }
                staged.scenes.push(drawing.stage(landed, *relation));
            }
            Ok(staged)
        })
        .await
    }

    pub async fn finish(&mut self, item: &Item<'_>) -> Result<(), ChanError> {
        if self.published.is_none() {
            return Err(busy());
        }
        if self.root_pending {
            let exclusive = item
                .fenced
                .reenter_exclusive_subset(item.op, item.grant.keys(), item.grant, item.cutoff)
                .await
                .map_err(|_| busy())?;
            self.work(item.ws, move |cursor, ws| {
                let root = cursor.install_root(ws);
                drop(exclusive.downgrade());
                root.into_result()
            })
            .await?;
            self.root_pending = false;
        }
        if self.installed.relations.is_none() {
            self.install_parts(item).await?;
        }
        if self.installed.staged.is_none() {
            loop {
                let keys = self
                    .published
                    .as_ref()
                    .ok_or_else(busy)?
                    .remaining_sources(32);
                let count = keys.len().max(1);
                let lease = if keys.is_empty() {
                    item.transition().await?
                } else {
                    item.share(keys).await?
                };
                let remaining = self
                    .work(item.ws, move |cursor, ws| {
                        let _lease = lease;
                        cursor.remove_sources(ws, count).into_result()
                    })
                    .await?;
                if remaining == 0 {
                    break;
                }
            }
            for (from, epoch, to) in self.intent().lineages() {
                item.fenced
                    .claim()
                    .transfer_history(from, to, epoch)
                    .map_err(|_| busy())?;
            }
            self.installed.staged = Some(self.stage(item).await?);
        }
        let lease = item.transition().await?;
        if self.installed.done.is_none() {
            let cover = lease.share();
            self.installed.done = Some(
                self.work(item.ws, move |cursor, ws| {
                    let _cover = cover;
                    cursor.commit(ws).into_result()
                })
                .await?,
            );
        }
        self.installed
            .staged
            .as_ref()
            .ok_or_else(busy)?
            .insert(item.tenant, &self.carries)?;
        item.tenant
            .gate
            .moves
            .publish(self.installed.done.as_ref().ok_or_else(busy)?);
        Ok(())
    }
}

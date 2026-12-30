//! Endpoints stay fenced until every attempted publication has settled
//! or transferred ownership. Only the successful prefix supplies links.

use super::*;
use crate::path_gate::collab_sessions::at_or_under;
use crate::path_gate::moves::recovery::{Debt, Pending};
use crate::path_gate::moves::transaction::{Carries, Item, Landing};
use crate::path_gate::{doc_sessions, scene_sessions, Op};
use crate::routes::files::MoveItem;
use chan_workspace::{
    ChanError, MoveArm, MoveClass, MoveFault, MovePlan, RenamePlan, RetainedLinks, RewritePlan,
    RewritePreview, SealedMove, Workspace,
};
use tokio::time::Instant;

pub(super) struct MoveBatch<'a> {
    state: &'a Arc<AppState>,
    ws: &'a Arc<Workspace>,
    window: Option<&'a str>,
    op: Op,
    cutoff: Instant,
}

#[derive(Default)]
pub(super) struct Answer {
    pub items: Vec<MoveItem>,
    pub renamed: Vec<(String, String)>,
    pub links: MovedLinks,
}

#[derive(Default)]
struct Flags {
    documents: Vec<Taken<doc_sessions::Leaving>>,
    drawings: Vec<Taken<scene_sessions::Leaving>>,
}

impl Flags {
    fn take(&mut self, from: &str) -> Self {
        let (documents, rest) = std::mem::take(&mut self.documents)
            .into_iter()
            .partition(|d| at_or_under(d.token.path(), from));
        self.documents = rest;
        let (drawings, rest) = std::mem::take(&mut self.drawings)
            .into_iter()
            .partition(|d| at_or_under(d.token.path(), from));
        self.drawings = rest;
        Self {
            documents,
            drawings,
        }
    }

    fn stands(&self) -> bool {
        self.documents
            .iter()
            .all(|d| !d.marked || d.token.owns_mark())
            && self
                .drawings
                .iter()
                .all(|d| !d.marked || d.token.owns_mark())
    }
}

struct Links {
    preview: Option<RewritePreview>,
    retained: RetainedLinks,
    live: std::collections::HashMap<String, std::sync::Weak<DocSession>>,
}

#[derive(Default)]
struct Attempt {
    intent: Option<String>,
    issued: bool,
    pending: Option<Debt>,
    moved: bool,
}

fn busy<T>(_: T) -> Response {
    crate::error::path_busy_response()
}

fn changed(plan: &RenamePlan, nothing: bool) -> Response {
    crate::error::path_changed_response(plan.from_path(), plan.to_path(), nothing)
}

fn refused(plan: &RenamePlan, error: ChanError, nothing: bool) -> Response {
    match error {
        ChanError::Cancelled => busy(()),
        ChanError::WriteConflict { .. }
        | ChanError::NotFound(_)
        | ChanError::SpecialFile { .. }
        | ChanError::DestinationInsideSource(_) => changed(plan, nothing),
        other => err_from(&other),
    }
}

fn partial(from: &str) -> Response {
    err_code(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("An earlier item moved. The move of {from} could not start."),
        "move_partial_busy",
        serde_json::json!({"path":from}),
    )
}

fn unfinished(plan: &RenamePlan, id: &str, landed: bool) -> Response {
    let to = plan.to_path();
    let message = if landed {
        format!("Moved to {to}.")
    } else {
        "The move may have landed.".into()
    };
    err_code(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("{message} Recovery is incomplete. Do not retry the move."),
        "move_recovery_pending",
        serde_json::json!({"path":plan.from_path(),"destination":to,"intent_id":id}),
    )
}
impl<'a> MoveBatch<'a> {
    pub(super) fn new(
        state: &'a Arc<AppState>,
        ws: &'a Arc<Workspace>,
        window: Option<&'a str>,
        op: Op,
        cutoff: Instant,
    ) -> Self {
        Self {
            state,
            ws,
            window,
            op,
            cutoff,
        }
    }

    pub(super) async fn run(
        self,
        items: &[TransferItem],
        paths: MutationPaths,
        destination: RenameDestination,
        missing: Vec<String>,
    ) -> Result<Answer, Response> {
        let generation = paths.lease.generation();
        let names: Vec<_> = items
            .iter()
            .map(|item| (item.from.clone(), item.to.clone()))
            .collect();
        let ws = self.ws.clone();
        let lease = paths.lease.share();
        let classes = run_blocking("classify move", move || {
            let _lease = lease;
            names
                .iter()
                .map(|(from, to)| MoveClass::classify(&ws, from, to))
                .collect::<Result<Vec<_>, _>>()
        })
        .await
        .map_err(IntoResponse::into_response)?
        .map_err(|error| err_from(&error))?;
        let mut hold = write_sessions_a_move_takes(
            self.state,
            self.ws,
            items,
            paths,
            &classes,
            destination,
            self.cutoff,
        )
        .await?;
        let preview = seal_move(
            self.state,
            &mut hold,
            self.ws,
            items,
            destination,
            missing,
            self.cutoff,
        )
        .await?;
        let ws = self.ws.clone();
        let lease = hold.paths.lease.share();
        let plans = std::mem::take(&mut hold.plans);
        let (plans, prepared) = run_blocking("plan durable moves", move || {
            let _lease = lease;
            let prepared = plans
                .iter()
                .zip(&classes)
                .map(|(plan, class)| {
                    let moved = ws.plan_move(class, plan)?;
                    if class.arm() == MoveArm::Stable
                        && moved.arm() == MoveArm::Fallback
                        && plan.destination_class() == RenameDestination::Absent
                    {
                        return Err(ChanError::WriteConflict {
                            current_mtime_ns: None,
                        });
                    }
                    Ok(moved)
                })
                .collect::<Result<Vec<_>, _>>();
            (plans, prepared)
        })
        .await
        .map_err(IntoResponse::into_response)?;
        let prepared = prepared.map_err(|error| refused(&plans[0], error, true))?;
        hold.plans = plans;
        let preparation = hold.paths.lease.share();
        let TurnedMove {
            documents,
            drawings,
            folders,
            plans,
            planned_live,
            provisional,
            mut fenced,
        } = hold.turn();
        let mut flags = Flags {
            documents,
            drawings,
        };
        let mut links = Links {
            preview: Some(preview),
            retained: RetainedLinks::new(),
            live: planned_live,
        };
        let mut grants = Vec::with_capacity(plans.len());
        for (plan, movement) in plans.iter().zip(&prepared) {
            let private = movement.reserved();
            if !private.is_empty() {
                fenced.extend(&private).map_err(busy)?;
            }
            grants.push(
                fenced
                    .grant(plan.from_path(), plan.to_path(), &private)
                    .map_err(busy)?,
            );
        }
        drop(preparation);
        let mut fenced = Arc::new(fenced);
        #[cfg(test)]
        for item in items {
            move_gap_hold::run(self.ws.root(), &item.from).await;
        }
        let mut answer = Answer::default();
        let mut release = Vec::new();
        let mut failed = None;
        let mut issued = false;
        for (index, (movement, grant)) in prepared.into_iter().zip(grants).enumerate() {
            let plan = &plans[index];
            let source = plan.from_path();
            let item = Item {
                tenant: &self.state.workspace,
                ws: self.ws,
                fenced: &fenced,
                grant: &grant,
                op: self.op,
                cutoff: Some(self.cutoff),
            };
            let mut attempt = Attempt::default();
            let taken = flags.take(source);
            let notes = note_move_ends(&self.state.self_writes, &items[index..=index], self.window);
            let outcome = self
                .publish(
                    &item,
                    movement,
                    &plans[index..],
                    taken,
                    &mut links,
                    &mut attempt,
                    !issued,
                )
                .await;
            issued |= attempt.issued;
            if !attempt.moved && !attempt.issued {
                withdraw_unmoved_notes(&self.state.self_writes, notes, None);
            }
            if attempt.moved {
                for (from, to) in plan.renamed() {
                    links.live.remove(from);
                    if self.op == Op::Transfer {
                        self.state.self_writes.note_from(from, self.window);
                        self.state.self_writes.note_from(to, self.window);
                    }
                }
                answer.renamed.extend_from_slice(plan.renamed());
                answer
                    .items
                    .push(items[index].moved(attempt.intent.clone()));
            }
            if let Some(id) = attempt.intent {
                if let Some(debt) = attempt.pending {
                    let held = Arc::get_mut(&mut fenced).expect("all batch jobs have joined");
                    let (part, grant) = held
                        .split(grant)
                        .expect("the sealed item still owns its prefixes");
                    self.state
                        .workspace
                        .recovery
                        .take(Pending::new(id, plan, part, grant, debt, generation));
                } else {
                    release.push(id);
                }
            }
            if let Err(response) = outcome {
                failed = Some(
                    if response.status() == StatusCode::SERVICE_UNAVAILABLE
                        && !answer.items.is_empty()
                        && !attempt.issued
                    {
                        partial(source)
                    } else if issued && self.op == Op::Move {
                        move_issued(response)
                    } else {
                        response
                    },
                );
                break;
            }
        }
        settle_tokens(flags.documents, flags.drawings, |_| false);
        drop(links.preview.take());
        if !issued && !folders.is_empty() {
            if let Ok(lease) = fenced.reenter(self.op, None).await {
                let ws = self.ws.clone();
                let _ = run_blocking("take back a move's folders", move || {
                    let _lease = lease;
                    take_back_folders(&ws, &folders, "move");
                })
                .await;
            }
        }
        let retained = if answer.items.is_empty() {
            None
        } else {
            let ws = self.ws.clone();
            let cutoff = self.cutoff;
            let mut retained = links.retained;
            Some(
                run_blocking("finish move links", move || {
                    retained.reopen_records(&ws, &|| Instant::now() >= cutoff);
                    retained.mark_released(&ws);
                    retained
                })
                .await
                .map_err(IntoResponse::into_response)?,
            )
        };
        drop(provisional);
        drop(fenced);
        let tenant = &self.state.workspace;
        for id in release {
            tenant.scenes.release_boards(&id);
        }
        tenant.docs.wake_docs();
        tenant.scenes.wake_scenes();
        if let Some(retained) = retained {
            let composed = if Instant::now() >= self.cutoff {
                Err(retained)
            } else {
                RewritePlan::compose(self.ws, retained)
            };
            match composed {
                Ok(composed) => match rewrite_moved_links(
                    self.state,
                    self.ws,
                    composed,
                    links.live,
                    generation,
                    self.cutoff,
                )
                .await
                {
                    Ok(updated) => answer.links = updated,
                    Err(error) => {
                        failed.get_or_insert_with(|| move_issued(error));
                    }
                },
                Err(uncertain) => answer.links.conflicts = uncertain.into_conflicts(),
            }
        }
        failed.map_or(Ok(answer), Err)
    }

    async fn seal(
        &self,
        item: &Item<'_>,
        movement: MovePlan,
        plan: &RenamePlan,
        flags: &mut Flags,
        carries: &mut Carries,
        attempt: &mut Attempt,
    ) -> Result<SealedMove, Response> {
        let from = plan.from_path();
        let to = plan.to_path();
        let target = |path: &str| format!("{to}{}", &path[from.len()..]);
        let paths: Vec<_> = item
            .fenced
            .sealed_keys()
            .iter()
            .filter(|path| at_or_under(path, from))
            .map(|path| (path.clone(), target(path)))
            .collect();
        item.tenant
            .docs
            .materialize_reaped(self.ws, &paths, item.fenced, item.grant, self.cutoff)
            .await;
        let mut docs = Vec::new();
        let mut drawings = Vec::new();
        let mut scenes = Vec::new();
        for taken in std::mem::take(&mut flags.documents) {
            let path = taken.token.path();
            let lease = item.share(vec![path.to_owned()]).await.map_err(busy)?;
            if let Some(doc) = item
                .tenant
                .docs
                .capture_move(
                    &taken.token,
                    &target(path),
                    self.ws,
                    &self.state.self_writes,
                    &lease,
                )
                .await
                .map_err(|error| refused(plan, error, true))?
            {
                docs.push(doc);
                flags.documents.push(taken);
            }
        }
        for taken in std::mem::take(&mut flags.drawings) {
            let path = taken.token.path();
            let lease = item.share(vec![path.to_owned()]).await.map_err(busy)?;
            if let Some(scene) = item
                .tenant
                .scenes
                .capture_move(&taken.token, &target(path), &lease)
                .await
                .map_err(|error| refused(plan, error, true))?
            {
                scenes.push(scene);
                drawings.push(taken);
            }
        }
        flags.drawings = drawings;
        let ws = self.ws.clone();
        let registry = item.tenant.docs.clone();
        let case_only = plan.destination_class() != RenameDestination::Absent;
        let (movement, evidence, docs) = run_blocking("read move sources", move || {
            let manifest = registry.move_manifest(&ws, &paths, &docs, scenes, case_only)?;
            let evidence = movement.read_sources(&ws, manifest)?;
            Ok::<_, ChanError>((movement, evidence, docs))
        })
        .await
        .map_err(IntoResponse::into_response)?
        .map_err(|error| refused(plan, error, true))?;
        let lease = item.transition().await.map_err(busy)?;
        let ws = self.ws.clone();
        let sealed = run_blocking("seal move sources", move || {
            let _lease = lease;
            movement.seal(&ws, evidence)
        })
        .await
        .map_err(IntoResponse::into_response)?;
        let sealed = match sealed {
            Ok(value) => value,
            Err(MoveFault::Unsealed(error)) => return Err(refused(plan, error, true)),
            Err(
                MoveFault::Unpublished { error, sealed } | MoveFault::Uncertain { error, sealed },
            ) => {
                attempt.intent = Some(sealed.intent_id().to_owned());
                attempt.pending = Some(Debt::Inspect(Carries::default()));
                return Err(refused(plan, error, true));
            }
            Err(MoveFault::NeedsSpare(_)) => unreachable!("only a publication needs a spare"),
        };
        let intent = sealed.intent_id().to_owned();
        attempt.intent = Some(intent);
        let intent = sealed.intent_id();
        let closing = async {
            for (taken, doc) in std::mem::take(&mut flags.documents).into_iter().zip(docs) {
                let lease = item.share(vec![doc.path().to_owned()]).await?;
                item.tenant
                    .docs
                    .end_move(taken.token, doc.new_path(), intent, &lease)
                    .await?;
                carries.documents.push(doc);
            }
            for taken in std::mem::take(&mut flags.drawings) {
                let path = taken.token.path().to_owned();
                let lease = item.share(vec![path.clone()]).await?;
                let carry = item
                    .tenant
                    .scenes
                    .end_move(taken.token, &target(&path), intent, &lease)
                    .await?;
                carries.drawings.push(carry);
            }
            Ok::<_, ChanError>(())
        }
        .await;
        if let Err(error) = closing {
            self.abort(item, sealed, std::mem::take(carries), attempt)
                .await;
            return Err(refused(plan, error, true));
        }
        Ok(sealed)
    }

    async fn abort(
        &self,
        item: &Item<'_>,
        sealed: SealedMove,
        carries: Carries,
        attempt: &mut Attempt,
    ) {
        let mut debt = Debt::Abort(Box::new(sealed), carries);
        for _ in 0..DISK_WRITE_ADMISSIONS {
            let lease = item
                .fenced
                .reenter_subset(self.op, item.grant.keys(), item.grant, None)
                .await;
            if let Ok(lease) = lease {
                match debt.abort(item.tenant, self.ws, item.fenced, lease).await {
                    Ok(()) => return,
                    Err(remaining) => debt = remaining,
                }
            }
        }
        attempt.pending = Some(debt);
    }

    async fn reserve(
        &self,
        item: &Item<'_>,
        suffix: &[RenamePlan],
        links: &mut Links,
    ) -> Result<
        (
            crate::path_gate::ExclusiveLease,
            chan_workspace::RenameReservation,
        ),
        Response,
    > {
        for _ in 0..DISK_WRITE_ADMISSIONS {
            let Ok(exclusive) = item
                .fenced
                .reenter_exclusive_subset(self.op, item.grant.keys(), item.grant, item.cutoff)
                .await
            else {
                continue;
            };
            if editors_closing(self.state) {
                return Err(editors_frozen_response("move"));
            }
            if let Some(reservation) = links.preview.as_ref().and_then(RewritePreview::stands) {
                return Ok((exclusive, reservation));
            }
            drop(exclusive);
            let lease = item.transition().await.map_err(busy)?;
            let ws = self.ws.clone();
            let registry = item.tenant.docs.clone();
            let plans = suffix.to_vec();
            let cutoff = self.cutoff;
            let mut preview = links.preview.take().ok_or_else(|| busy(()))?;
            let (preview, live) = run_blocking("replan a move's links", move || {
                let _lease = lease;
                let live = planned_sessions(&registry, &[]);
                preview.replan_suffix(&ws, &plans, &|path| live.contains_key(path), &|| {
                    Instant::now() >= cutoff
                })?;
                Ok::<_, ChanError>((preview, live))
            })
            .await
            .map_err(IntoResponse::into_response)?
            .map_err(busy)?;
            links.preview = Some(preview);
            for (path, session) in live {
                links.live.entry(path).or_insert(session);
            }
        }
        Err(busy(()))
    }

    #[allow(clippy::too_many_arguments)]
    async fn publish(
        &self,
        item: &Item<'_>,
        movement: MovePlan,
        suffix: &[RenamePlan],
        mut flags: Flags,
        links: &mut Links,
        attempt: &mut Attempt,
        nothing: bool,
    ) -> Result<(), Response> {
        let plan = &suffix[0];
        let mut carries = Carries::default();
        if !flags.stands() {
            return Err(changed(plan, nothing));
        }
        let mut sealed = if movement.arm() == MoveArm::Stable {
            Some(
                self.seal(item, movement, plan, &mut flags, &mut carries, attempt)
                    .await?,
            )
        } else {
            None
        };
        let published = loop {
            let (exclusive, reservation) = match self.reserve(item, suffix, links).await {
                Ok(guard) => guard,
                Err(answer) => {
                    if let Some(sealed) = sealed {
                        self.abort(item, sealed, carries, attempt).await;
                    }
                    return Err(answer);
                }
            };
            #[cfg(test)]
            move_exclusive_hold::run(self.ws.root(), plan.from_path()).await;
            let ws = self.ws.clone();
            let rename = plan.clone();
            let result = run_blocking("publish move", move || {
                let published = match sealed {
                    Some(sealed) => ws.publish_move(sealed).map(|mut cursor| {
                        let root_pending = cursor.intent().declares_history()
                            && cursor.install_root(&ws).into_result().is_err();
                        (true, Some((cursor, root_pending)))
                    }),
                    None => ws
                        .rename_planned(&rename)
                        .map(|moved| (moved, None))
                        .map_err(MoveFault::Unsealed),
                };
                #[cfg(test)]
                if published.is_ok() {
                    move_renamed_step::run(ws.root(), rename.from_path());
                }
                let lease = exclusive.downgrade();
                let recorded = if matches!(published, Ok((true, _))) {
                    #[cfg(test)]
                    move_downgraded_step::run(ws.root(), rename.from_path());
                    Some(ws.record_renames(&[&rename]))
                } else {
                    None
                };
                reservation.finish();
                (lease, published, recorded)
            })
            .await;
            let (lease, published, recorded) = match result {
                Ok(result) => result,
                Err(error) => {
                    if attempt.intent.is_some() {
                        attempt.pending = Some(Debt::Inspect(carries));
                        attempt.issued = true;
                    }
                    return Err(error.into_response());
                }
            };
            match published {
                Ok((moved, published)) => {
                    attempt.moved = moved;
                    attempt.issued = moved;
                    if let Some(recorded) = recorded {
                        let retained = links
                            .preview
                            .as_mut()
                            .expect("reserved from this preview")
                            .retain(&mut links.retained, plan, &recorded);
                        debug_assert!(retained);
                    }
                    #[cfg(test)]
                    move_settle_hold::run(self.ws.root(), plan.from_path()).await;
                    drop(lease);
                    break published;
                }
                Err(MoveFault::NeedsSpare(mut next)) => {
                    let ws = self.ws.clone();
                    let (next, result) = run_blocking("switch move spare", move || {
                        let _lease = lease;
                        let result = next.switch_spare(&ws).into_result();
                        (next, result)
                    })
                    .await
                    .map_err(IntoResponse::into_response)?;
                    if let Err(error) = result {
                        self.abort(item, *next, carries, attempt).await;
                        return Err(refused(plan, error, nothing));
                    }
                    sealed = Some(*next);
                }
                Err(MoveFault::Unpublished { error, sealed }) => {
                    drop(lease);
                    self.abort(item, *sealed, carries, attempt).await;
                    return Err(refused(plan, error, nothing));
                }
                Err(MoveFault::Uncertain { sealed, .. }) => {
                    drop(lease);
                    attempt.issued = true;
                    attempt.pending = Some(Debt::Inspect(carries));
                    return Err(unfinished(plan, sealed.intent_id(), false));
                }
                Err(MoveFault::Unsealed(error)) => return Err(refused(plan, error, nothing)),
            }
        };
        if let Some((cursor, root_pending)) = published {
            let mut landing = Landing::new(cursor, carries, root_pending);
            let finish = Item {
                cutoff: None,
                ..*item
            };
            for wait in [0, 50, 200] {
                if wait != 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                }
                match landing.finish(&finish).await {
                    Ok(()) => {
                        #[cfg(test)]
                        if let Some(error) =
                            move_settle_hold::failure(self.ws.root(), plan.from_path())
                        {
                            return Err(error);
                        }
                        return Ok(());
                    }
                    Err(error) => {
                        tracing::warn!(%error, path = %plan.from_path(), "a move's installation did not finish")
                    }
                }
            }
            let id = attempt.intent.as_deref().expect("published sealed move");
            attempt.pending = Some(Debt::Install(Box::new(landing)));
            return Err(unfinished(plan, id, true));
        }
        let gone = attempt.moved && plan.destination_class() == RenameDestination::Absent;
        settle_tokens(flags.documents, flags.drawings, |_| gone);
        if gone {
            let paths: Vec<_> = item
                .fenced
                .sealed_keys()
                .iter()
                .filter(|path| at_or_under(path, plan.from_path()))
                .cloned()
                .collect();
            for keys in paths.chunks(32) {
                let lease = item
                    .fenced
                    .reenter_subset(self.op, keys.to_vec(), item.grant, None)
                    .await
                    .map_err(busy)?;
                for path in keys {
                    item.tenant
                        .docs
                        .retire_removed(path, self.ws, &lease)
                        .await
                        .map_err(|error| err_from(&error))?;
                }
            }
        }
        #[cfg(test)]
        if let Some(error) = move_settle_hold::failure(self.ws.root(), plan.from_path()) {
            return Err(error);
        }
        Ok(())
    }
}

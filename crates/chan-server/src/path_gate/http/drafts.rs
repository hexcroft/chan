//! Drafts route.
//!
//! Workspace draft routes serve the sidecar Drafts capability. Their file
//! identities carry a root and lifetime ID so a path in the user's root
//! cannot alias a draft of the same name.
//!
//! The operations that create and discard a draft admit no path at the
//! gate. Each checks its admit, reads the cell once for its workspace, in
//! the generation the admit was minted in
//! ([`TenantWorkspace::with_cell_in`]), lets the cell go, and does its work
//! on the blocking pool, where it judges the gate's life once more
//! immediately before each write to the draft store ([`LastJudge`]). A gate
//! that closed or left the admit's generation refuses the operation as busy
//! at either point, with nothing written.
//!
//! The operation that promotes a draft admits the paths it publishes at, and
//! works in the workspace it read from the cell: its staging is handed that
//! workspace beside the draft's lifecycle.

use std::convert::Infallible;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chan_workspace::{
    ChanError, DraftLifecycle, DraftPromoteReport, PromotionMode, PromotionPlan, PromotionRefusal,
    PromotionRetirement, PublishArm, PublishedPromotion, StagedPromotion, WorkspacePath,
};

use crate::bulk_transfer::{
    BulkCancel, BulkOutcome, ClaimedBulkJob, ParkedBulkJob, Staged, Staging,
};
use crate::error::{err, err_code, err_from, err_state, path_busy_response};
use crate::extract::Json;
use crate::path_gate::doc_sessions::Destination;
use crate::path_gate::http::files::{draft_event, editors_closing, editors_frozen_response};
#[cfg(test)]
use crate::path_gate::http::Nonce;
use crate::path_gate::op::{
    Admit, DiagramCreate, DraftCreate, DraftDiscard, OpRefused, PromoteDraft,
};
#[cfg(test)]
use crate::path_gate::op::{Source, TypedOp};
#[cfg(test)]
use crate::path_gate::witness::{Effect, EffectRecord, RetirementOutcome};
#[cfg(test)]
use crate::path_gate::PathGate;
use crate::path_gate::{
    Busy, ExclusiveLease, FencedPaths, Lease, MutationPaths, Op, Refused, TenantWorkspace,
    ADMISSION_WAIT,
};
#[cfg(test)]
use crate::route_authority::OpId;
use crate::routes::drafts::{
    draft_id_from_identity, draft_name_from_identity, draft_seed_for_body, promote_mode_label,
    DraftCreateResponse, DraftPromoteResponse, TaggedDraftCreateResponse,
    TaggedDraftPromotePayload, TaggedDraftPromoteResponse, NEW_DIAGRAM_CONTENT,
};
#[cfg(test)]
use crate::routes::drafts::{inspect_draft_sync, NEW_DRAFT_CONTENT, NEW_SLIDES_CONTENT};
use crate::routes::files::FileIdentity;
use crate::routes::{run_blocking, run_to_end, DropOnPool, PoolJobFailed};
use crate::self_writes::SelfWriteReservation;
use crate::state::AppState;

/// Why the work of a draft operation on the blocking pool did not end well.
#[derive(Debug)]
enum DraftRefused {
    /// The gate's last judge refused the write, with nothing written.
    Op(OpRefused),
    /// The workspace's own error.
    Failed(ChanError),
}

impl From<OpRefused> for DraftRefused {
    fn from(refused: OpRefused) -> Self {
        Self::Op(refused)
    }
}

impl From<ChanError> for DraftRefused {
    fn from(error: ChanError) -> Self {
        Self::Failed(error)
    }
}

impl IntoResponse for DraftRefused {
    fn into_response(self) -> Response {
        match self {
            Self::Op(refused) => refused.into_response(),
            Self::Failed(error) => err_from(&error),
        }
    }
}

/// The last judge of a draft operation that let the cell go to do its work:
/// whether the tenant's gate is still open in the generation the operation's
/// admit was minted in. The work asks it immediately before each write to
/// the draft store, on the thread that writes, so a reset or an import that
/// closed the gate, or began another generation, since the cell was read
/// refuses the write.
struct LastJudge {
    tenant: TenantWorkspace,
    expected: u64,
}

impl LastJudge {
    /// The judge of `tenant`'s gate for an admit minted in `expected`.
    fn of(tenant: &TenantWorkspace, expected: u64) -> Self {
        Self {
            tenant: tenant.clone(),
            expected,
        }
    }

    fn open(&self) -> Result<(), OpRefused> {
        #[cfg(test)]
        self.tenant
            .gate
            .test_witness()
            .step(crate::path_gate::witness::Step::Released);
        self.tenant.open_in(self.expected)
    }
}

/// Where a draft operation's records are written, in tests: its tenant's
/// gate, under the nonce of the request its admit was minted for and in the
/// generation the admit was minted in.
#[cfg(test)]
#[derive(Clone)]
struct Records {
    gate: Arc<PathGate>,
    nonce: Nonce,
    generation: u64,
}

#[cfg(test)]
impl Records {
    /// The records of an operation of `tenant` whose admit was minted at
    /// `source`, in `generation`.
    fn of(tenant: &TenantWorkspace, source: Source, generation: u64) -> Self {
        Self {
            gate: Arc::clone(&tenant.gate),
            nonce: source.nonce(),
            generation,
        }
    }

    fn effect(&self, effect: Effect) {
        self.gate.test_witness().effect(EffectRecord {
            nonce: self.nonce,
            generation: self.generation,
            effect,
        });
    }

    /// Note a change `op` made to the draft store: the draft `draft` of the
    /// lifetime `id`, made or discarded.
    fn sidecar(&self, op: OpId, draft: &str, id: &str) {
        self.effect(Effect::Sidecar {
            op,
            draft: draft.to_owned(),
            id: id.to_owned(),
        });
    }

    /// Note a promotion's look at the source of `staged`, and whether the
    /// draft still stood as it was staged.
    fn source_check(&self, staged: &StagedPromotion, stands: bool) {
        let plan = staged.plan();
        self.effect(Effect::SourceCheck {
            draft: plan.name().to_owned(),
            id: plan.lifetime_id().to_owned(),
            stands,
        });
    }

    /// Note a promotion's retirement of the draft `lifecycle` holds, as the
    /// workspace answered it.
    fn retirement(
        &self,
        lifecycle: &DraftLifecycle,
        retired: &chan_workspace::Result<PromotionRetirement>,
    ) {
        let outcome = match retired {
            Ok(PromotionRetirement::Retired(_)) => RetirementOutcome::Retired,
            Ok(PromotionRetirement::KeptChanged { .. }) => RetirementOutcome::KeptChanged,
            Err(ChanError::StaleDraft { .. }) => RetirementOutcome::StaleDraft,
            Err(ChanError::DraftBroken { .. }) => RetirementOutcome::DraftBroken,
            Err(_) => RetirementOutcome::Failed,
        };
        self.effect(Effect::Retirement {
            draft: lifecycle.name().to_owned(),
            id: lifecycle.id().to_owned(),
            outcome,
        });
    }
}

/// What a promotion keeps of the request that asked for it: the window it
/// was asked for and, in tests, where its records are written.
struct Asker {
    window: Option<String>,
    #[cfg(test)]
    records: Records,
}

impl TenantWorkspace {
    /// Create a fresh draft directory with a seeded `draft.md`, published
    /// whole, and announce it for the request's window.
    ///
    /// A name being created in this process is reserved, so concurrent
    /// creators here never pick the same one. A name taken meanwhile by a
    /// trash restore or another process makes the create answer
    /// `PathAlreadyExists`, and the operation tries once more with a
    /// re-resolved name.
    ///
    /// Refused with nothing made: an admit that is not this tenant's own for
    /// this operation; a body that names an unknown seed (400); a gate that
    /// is closed or has left the admit's generation, before the cell is read
    /// or before a try of the create (503 `path_busy`); and a cell that is
    /// held or empty in that generation.
    pub(crate) async fn op_draft_create(
        &self,
        state: &Arc<AppState>,
        admit: Admit<DraftCreate>,
    ) -> Response {
        let admitted = match admit.verify_on(self, state) {
            Ok(admitted) => admitted,
            Err(refused) => return refused.into_response(),
        };
        #[cfg(test)]
        let records = Records::of(self, admitted.source, admitted.expected);
        let expected = admitted.expected;
        let (window, body) = admitted.input;
        let seed = match draft_seed_for_body(&body) {
            Ok(seed) => seed,
            Err(message) => return err(StatusCode::BAD_REQUEST, message),
        };
        let workspace = match self.with_cell_in(expected, |cell| Arc::clone(&cell.workspace)) {
            Ok(workspace) => workspace,
            Err(refused) => return refused.into_response(),
        };
        let judge = LastJudge::of(self, expected);
        let source_w = window.window().map(str::to_string);
        let events_tx = state.events_tx.clone();
        let result = run_blocking("create draft", move || {
            let (name, id) = create_draft_sync(&workspace, seed, || judge.open())?;
            #[cfg(test)]
            records.sidecar(DraftCreate::ID, &name, &id);
            let primary = FileIdentity::draft(format!("{name}/draft.md"), id);
            #[cfg(test)]
            crate::routes::announce_hold::after_store(source_w.as_deref());
            let event = draft_event("created", primary.clone(), None, source_w.as_deref());
            let _ = events_tx.send(event);
            Ok::<_, DraftRefused>((name, primary))
        })
        .await;

        let (name, primary) = match result {
            Ok(Ok(pair)) => pair,
            Ok(Err(refused)) => return refused.into_response(),
            Err(failed) => return failed.into_response(),
        };

        Json(TaggedDraftCreateResponse {
            base: DraftCreateResponse {
                path: primary.path.clone(),
                name,
            },
            primary,
        })
        .into_response()
    }

    /// Create a fresh draft directory with a seeded `<name>.excalidraw`
    /// board inside, as [`Self::op_draft_create`] creates a note. The
    /// diagram is a real draft, promotable and discardable, whose primary
    /// file is the Excalidraw scene rather than `draft.md`.
    ///
    /// Refused with nothing made: an admit that is not this tenant's own for
    /// this operation; a gate that is closed or has left the admit's
    /// generation, before the cell is read or before a try of the create
    /// (503 `path_busy`); and a cell that is held or empty in that
    /// generation.
    pub(crate) async fn op_diagram_create(
        &self,
        state: &Arc<AppState>,
        admit: Admit<DiagramCreate>,
    ) -> Response {
        let admitted = match admit.verify_on(self, state) {
            Ok(admitted) => admitted,
            Err(refused) => return refused.into_response(),
        };
        #[cfg(test)]
        let records = Records::of(self, admitted.source, admitted.expected);
        let expected = admitted.expected;
        let window = admitted.input;
        let workspace = match self.with_cell_in(expected, |cell| Arc::clone(&cell.workspace)) {
            Ok(workspace) => workspace,
            Err(refused) => return refused.into_response(),
        };
        let judge = LastJudge::of(self, expected);
        let source_w = window.window().map(str::to_string);
        let events_tx = state.events_tx.clone();
        let result = run_blocking("create diagram", move || {
            let (name, path, id) = create_diagram_sync(&workspace, || judge.open())?;
            #[cfg(test)]
            records.sidecar(DiagramCreate::ID, &name, &id);
            let primary = FileIdentity::draft(path, id);
            #[cfg(test)]
            crate::routes::announce_hold::after_store(source_w.as_deref());
            let event = draft_event("created", primary.clone(), None, source_w.as_deref());
            let _ = events_tx.send(event);
            Ok::<_, DraftRefused>((name, primary))
        })
        .await;

        let (name, primary) = match result {
            Ok(Ok(pair)) => pair,
            Ok(Err(refused)) => return refused.into_response(),
            Err(failed) => return failed.into_response(),
        };

        Json(TaggedDraftCreateResponse {
            base: DraftCreateResponse {
                path: primary.path.clone(),
                name,
            },
            primary,
        })
        .into_response()
    }

    /// Discard the draft the request's body names and announce it for the
    /// request's window. A draft named by a file of it and its lifetime id
    /// is closed to new pins first, which waits for the pins it has; a
    /// broken draft named by its bare name alone is discarded as it is.
    ///
    /// Refused with nothing discarded: an admit that is not this tenant's
    /// own for this operation; a gate that is closed or has left the admit's
    /// generation, before the cell is read or, once the draft is closed and
    /// its file checked, before the discard (503 `path_busy`), the draft
    /// then open again; a cell that is held or empty in that generation;
    /// and a source the workspace refuses.
    pub(crate) async fn op_draft_discard(
        &self,
        state: &Arc<AppState>,
        admit: Admit<DraftDiscard>,
    ) -> Response {
        let admitted = match admit.verify_on(self, state) {
            Ok(admitted) => admitted,
            Err(refused) => return refused.into_response(),
        };
        #[cfg(test)]
        let records = Records::of(self, admitted.source, admitted.expected);
        let expected = admitted.expected;
        let (window, payload) = admitted.input;
        let workspace = match self.with_cell_in(expected, |cell| Arc::clone(&cell.workspace)) {
            Ok(workspace) => workspace,
            Err(refused) => return refused.into_response(),
        };
        let judge = LastJudge::of(self, expected);
        let source_w = window.window().map(str::to_string);
        let events_tx = state.events_tx.clone();
        let result = run_blocking("discard draft", move || {
            discard_draft_sync(&workspace, &payload.source, || judge.open())?;
            #[cfg(test)]
            records.sidecar(
                DraftDiscard::ID,
                draft_name_from_identity(&payload.source).expect("a discarded draft was named"),
                payload.source.draft_id.as_deref().unwrap_or_default(),
            );
            #[cfg(test)]
            crate::routes::announce_hold::after_store(source_w.as_deref());
            let event = draft_event("discarded", payload.source, None, source_w.as_deref());
            let _ = events_tx.send(event);
            Ok::<_, DraftRefused>(())
        })
        .await;

        match result {
            Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
            Ok(Err(refused)) => refused.into_response(),
            Err(failed) => failed.into_response(),
        }
    }
}

/// Returns the draft's name, its primary's path and its lifetime ID.
/// `before_write` is asked immediately before each try of the create, and
/// its refusal ends the work with nothing made.
fn create_diagram_sync(
    workspace: &chan_workspace::Workspace,
    before_write: impl Fn() -> Result<(), OpRefused>,
) -> Result<(String, String, String), DraftRefused> {
    for _ in 0..2 {
        let name = workspace.next_untitled_draft_name()?;
        #[cfg(test)]
        tests::collide_next_name(workspace, &name);
        let leaf = format!("{name}.excalidraw");
        before_write()?;
        match workspace.create_draft(&name, &leaf, NEW_DIAGRAM_CONTENT) {
            Ok(id) => {
                let path = format!("{name}/{leaf}");
                return Ok((name, path, id));
            }
            Err(chan_workspace::ChanError::PathAlreadyExists(_)) => {
                continue;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(chan_workspace::ChanError::Io(
        "race condition picking next untitled diagram name (retried 2x)".to_string(),
    )
    .into())
}

/// Returns the draft's name and its lifetime ID. `before_write` is asked
/// immediately before each try of the create, and its refusal ends the work
/// with nothing made.
fn create_draft_sync(
    workspace: &chan_workspace::Workspace,
    seed: &str,
    before_write: impl Fn() -> Result<(), OpRefused>,
) -> Result<(String, String), DraftRefused> {
    for _ in 0..2 {
        let name = workspace.next_untitled_draft_name()?;
        #[cfg(test)]
        tests::collide_next_name(workspace, &name);
        before_write()?;
        match workspace.create_draft(&name, "draft.md", seed) {
            Ok(id) => return Ok((name, id)),
            Err(chan_workspace::ChanError::PathAlreadyExists(_)) => {
                continue;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(chan_workspace::ChanError::Io(
        "race condition picking next untitled draft name (retried 2x)".to_string(),
    )
    .into())
}

impl TenantWorkspace {
    /// Promote a draft into the workspace, as one task that runs to its end
    /// whether or not its request is still there to be answered: a request
    /// dropped once the operation runs drops only the answer, and a promotion
    /// already published still announces itself.
    ///
    /// The draft is looked at and the promotion planned on the blocking pool
    /// with nothing held. A draft with companions then takes a slot of the
    /// tenant's transfer lane, before anything is asked of the path gate. The
    /// mutation's admission and the draft's lifecycle are had together under
    /// one admission deadline; a draft that a pin or another lifecycle holds
    /// lets everything go and is tried again on a pace. Under the admission
    /// the promotion looks at the editors' close, at its requested name and at
    /// the folders above it, and prepares the paths it places for what lands
    /// there. A draft of one file is then staged, published and settled by one
    /// job on the blocking pool under a share of the admission's lease. A
    /// draft with companions turns its admission into its fences, is staged on
    /// a lane worker with the fences alone held, and is published under an
    /// exclusive re-entry of its sealed keys, then settled with that lease
    /// turned shared.
    ///
    /// Refused with nothing promoted, before any of that: an admit that is not
    /// this tenant's own for this operation, and a cell that is held or empty.
    pub(crate) async fn op_promote_draft(
        &self,
        state: &Arc<AppState>,
        admit: Admit<PromoteDraft>,
    ) -> Response {
        let admitted = match admit.verify_on(self, state) {
            Ok(admitted) => admitted,
            Err(refused) => return refused.into_response(),
        };
        #[cfg(test)]
        let records = Records::of(self, admitted.source, admitted.expected);
        let expected = admitted.expected;
        let (window, payload) = admitted.input;
        // The promotion's task outlives this call's borrow of the state.
        let state = Arc::clone(state);
        let workspace = match self.snapshot().map(|(workspace, _)| workspace) {
            Ok(workspace) => workspace,
            Err(error) => return err_state(&error),
        };
        let asker = Asker {
            window: window.window().map(str::to_string),
            #[cfg(test)]
            records,
        };
        let promoting = promote(state, workspace, payload, asker, expected);
        let promoted = run_to_end("promote draft", promoting).await;
        promoted.unwrap_or_else(IntoResponse::into_response)
    }
}

/// Discard the draft `source` names in `workspace`. `before_write` is asked
/// immediately before each of the two discards: a broken draft's, named by
/// no lifetime id, and a draft's once its lifecycle is had, which can wait
/// for the draft's pins, and its source is checked. Its refusal ends the
/// work with nothing discarded, and a lifecycle that was had is let go
/// unretired, which opens the draft again.
fn discard_draft_sync(
    workspace: &Arc<chan_workspace::Workspace>,
    source: &FileIdentity,
    before_write: impl Fn() -> Result<(), OpRefused>,
) -> Result<(), DraftRefused> {
    let name = draft_name_from_identity(source)?;
    let Some(id) = source.draft_id.as_deref() else {
        before_write()?;
        workspace.discard_broken_draft(name)?;
        return Ok(());
    };
    if id.is_empty() {
        return Err(chan_workspace::ChanError::Io(
            "a draft source requires a nonempty draft_id".into(),
        )
        .into());
    }
    let mut lifecycle = workspace.begin_draft_lifecycle(name, id)?;
    if source.path == name {
        if !matches!(
            workspace.inspect_draft(name),
            Err(chan_workspace::ChanError::DraftBroken { .. })
        ) {
            return Err(chan_workspace::ChanError::Io(
                "a bare draft name may discard only a broken draft".into(),
            )
            .into());
        }
    } else {
        workspace.draft_files()?.check_file(&source.path, id)?;
    }
    before_write()?;
    workspace.discard_draft(name)?;
    lifecycle.retire();
    Ok(())
}

/// What a promotion the transfer lane ended answers: the lane shut down
/// while it held the promotion's slot, and nothing was promoted.
const PROMOTION_INCOMPLETE: &str = "promotion did not complete";

/// What a close of the editors names a refused promotion as.
const PROMOTION: &str = "promotion";

/// The pace a promotion asks for its draft's lifecycle on while a pin or
/// another lifecycle of the same lifetime holds the draft.
const LIFECYCLE_PACE: std::time::Duration = std::time::Duration::from_millis(10);

/// How many exclusive admissions a staged folder promotion makes for its
/// publication before it removes its stage and answers busy.
const PUBLISH_ADMISSIONS: usize = 3;

/// A promotion's whole flow, answered, its admission made in the generation
/// `expected` its request was minted in.
async fn promote(
    state: Arc<AppState>,
    workspace: Arc<chan_workspace::Workspace>,
    payload: TaggedDraftPromotePayload,
    asker: Asker,
    expected: u64,
) -> Response {
    match promotion(state, workspace, payload, asker, expected).await {
        Ok(Publication::File(publication)) => publication.run().await,
        Ok(Publication::Folder(publication)) => publication.run().await,
        Err(answer) => answer,
    }
}

/// A promotion up to its publication, a refusal on the way answered with
/// everything it took let go: the draft's looks and the plan; a lane slot,
/// for a draft with companions; the admission with the draft's lifecycle,
/// in the generation `expected`; the looks and the preparation under them;
/// and, for a draft with companions, the stage and the claim with its
/// exclusive lease.
async fn promotion(
    state: Arc<AppState>,
    workspace: Arc<chan_workspace::Workspace>,
    payload: TaggedDraftPromotePayload,
    asker: Asker,
    expected: u64,
) -> Result<Publication, Response> {
    let TaggedDraftPromotePayload { source, target } = payload;
    let planned = run_blocking("plan a draft's promotion", {
        let (workspace, source) = (Arc::clone(&workspace), source.clone());
        move || plan_draft_promotion(&workspace, &source, &target)
    })
    .await;
    let plan = match planned {
        Ok(Ok(plan)) => plan,
        Ok(Err(answer)) => return Err(*answer),
        Err(failed) => return Err(failed.into_response()),
    };
    let slot = match plan.mode() {
        PromotionMode::File => None,
        PromotionMode::NewFolder | PromotionMode::MergeFolder => {
            Some(promotion_slot(&state).await?)
        }
    };
    let admitted = admit_with_lifecycle(&state, &workspace, &plan, expected).await?;
    let plan = look_and_prepare(&state, &workspace, plan, &admitted).await?;
    let publish = PublishJob::new(state, workspace, &plan, source, asker);
    match slot {
        None => Ok(Publication::File(Box::new(FilePublication {
            admitted,
            plan,
            publish,
        }))),
        Some(slot) => {
            let publication = stage_and_claim(slot, admitted, plan, publish).await?;
            Ok(Publication::Folder(Box::new(publication)))
        }
    }
}

/// A promotion that reached its publication: a draft of one file, still
/// under its admission, or a draft with companions, claimed with its
/// exclusive lease.
enum Publication {
    File(Box<FilePublication>),
    Folder(Box<PromotionPublication>),
}

/// The looks and the plan of a promotion, on the blocking pool with nothing
/// held, in the order of the answers a draft gets elsewhere: the tagged
/// identity; the draft's marker, whose lifetime must be the payload's, a
/// marker that is gone or holds another lifetime answered `draft_stale`
/// and a broken draft answered as broken; the payload's file in the draft;
/// then the plan, which reads the lifetime again itself. The look at the
/// payload's file reads the marker again and nothing of the file, so a
/// marker it finds gone, short or unreadable is a lifetime that ended since
/// the first look and is `draft_stale` too; its other answers are the
/// payload's or the disk's and are answered as themselves. The plan is
/// made once: what differs from it later refuses.
fn plan_draft_promotion(
    workspace: &chan_workspace::Workspace,
    source: &FileIdentity,
    target: &str,
) -> Result<PromotionPlan, Box<Response>> {
    let refused = |error: ChanError| Box::new(err_from(&error));
    let name = draft_name_from_identity(source).map_err(refused)?;
    let id = draft_id_from_identity(source).map_err(refused)?;
    match workspace.draft_id(name) {
        Ok(current) if current == id => {}
        Ok(_) | Err(ChanError::NotFound(_)) => return Err(refused(stale_draft(name))),
        Err(error) => return Err(refused(error)),
    }
    #[cfg(test)]
    promotion_step::run(workspace.root(), target, promotion_step::Step::Looked);
    let files = workspace.draft_files().map_err(refused)?;
    match files.check_file(&source.path, id) {
        Ok(_) => {}
        Err(ChanError::DraftBroken { .. } | ChanError::NotFound(_)) => {
            return Err(refused(stale_draft(name)))
        }
        Err(error) => return Err(refused(error)),
    }
    workspace
        .plan_promotion(name, id, target)
        .map_err(|error| Box::new(planning_refusal(&error, target)))
}

/// A slot of the tenant's transfer lane for a promotion of a draft with
/// companions, taken before anything is asked of the path gate and parked
/// with nothing staged in it: a full lane is the answer, and a job the lane
/// ended answers that the promotion did not complete.
async fn promotion_slot(state: &AppState) -> Result<ParkedBulkJob<()>, Response> {
    let job = state
        .bulk_transfer
        .submit_parking::<(), Infallible, _>(|_| Staging::Park(()))
        .map_err(IntoResponse::into_response)?;
    match job.outcome().await {
        BulkOutcome::Done(Staged::Parked(slot)) => Ok(slot),
        _ => Err(promotion_incomplete()),
    }
}

/// What a promotion holds from its admission until its publication, in the
/// order it lets them go on a refusal: the draft's lifecycle, which
/// reopens the draft, then the admission.
struct Admitted {
    lifecycle: DraftLifecycle,
    paths: MutationPaths,
}

/// Admit the promotion and take its draft's lifecycle, both by one deadline
/// an admission's wait from now. The lifecycle is asked for right after
/// each admission, with nothing awaited between: a pin or another lifecycle
/// of the lifetime lets the admission go whole, and the next try waits for
/// the pace with nothing held. Both ends are judged by the clock when the
/// task runs again, which can be late: a pace that ends at or past the
/// deadline answers `draft_busy`; an admission that does, or that is
/// granted at or past it, is `path_busy`, a re-admission's included; a
/// lifetime the try finds retired or replaced is `draft_stale`. Every
/// admission is made in the generation `expected`, and a gate that left it
/// refuses the try at once, `path_busy`.
async fn admit_with_lifecycle(
    state: &AppState,
    workspace: &Arc<chan_workspace::Workspace>,
    plan: &PromotionPlan,
    expected: u64,
) -> Result<Admitted, Response> {
    let start = tokio::time::Instant::now();
    let deadline = start + ADMISSION_WAIT;
    let mut pace = tokio::time::interval_at(start + LIFECYCLE_PACE, LIFECYCLE_PACE);
    pace.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut admitted = admit_promotion(state, workspace, plan, deadline, expected).await;
    loop {
        let paths = admitted?;
        // The gate judges the deadline when an admission begins, and a key
        // let go after it can still be handed to a waiter.
        if tokio::time::Instant::now() >= deadline {
            drop(paths);
            return Err(path_busy_response());
        }
        match workspace.try_begin_draft_lifecycle(plan.name(), plan.lifetime_id()) {
            Ok(Some(lifecycle)) => return Ok(Admitted { lifecycle, paths }),
            Ok(None) => drop(paths),
            Err(error) => {
                drop(paths);
                return Err(err_from(&error));
            }
        }
        // A tick answers the instant it was due, not the one it was polled
        // at, so the clock says whether the pace ended in time.
        match tokio::time::timeout_at(deadline, pace.tick()).await {
            Ok(_) if tokio::time::Instant::now() < deadline => {}
            _ => return Err(err_from(&busy_draft(plan.name()))),
        }
        // Each try is a fresh admission, made with nothing held.
        admitted = admit_promotion(state, workspace, plan, deadline, expected).await;
    }
}

/// One admission of a promotion by `deadline` in the generation `expected`
/// ([`promotion_keys`]).
async fn admit_promotion(
    state: &AppState,
    workspace: &Arc<chan_workspace::Workspace>,
    plan: &PromotionPlan,
    deadline: tokio::time::Instant,
    expected: u64,
) -> Result<MutationPaths, Response> {
    let (prefixes, exact) = promotion_keys(plan);
    let admitted = state
        .workspace
        .admit_mutation(
            workspace,
            Op::Create,
            expected,
            &prefixes,
            &exact,
            Some(deadline),
        )
        .await;
    match admitted {
        Ok(paths) => Ok(paths),
        Err(Refused::Busy) => Err(path_busy_response()),
        Err(Refused::Held(intent)) => Err(crate::error::move_unverified(&intent)),
        Err(Refused::Failed(error)) => Err(err_from(&error)),
    }
}

/// What a promotion's admission claims, and what it holds by exact keys
/// beside them. A file claims its target. A new folder claims the stem and
/// the requested name, which nothing lands at but which the plan judged
/// free. A merge claims the requested name and each entry it places in the
/// stem, and keys the stem: a merge places into a folder that is there, so
/// it never claims it. The folder that holds the target is keyed in every
/// mode and claimed in none.
fn promotion_keys(plan: &PromotionPlan) -> (Vec<String>, Vec<String>) {
    let mut exact = vec![plan.parent_path().to_owned()];
    let Some(stem) = plan.stem_path() else {
        return (vec![plan.target_path().to_owned()], exact);
    };
    let mut prefixes = vec![plan.requested_path().to_owned()];
    if plan.mode() == PromotionMode::MergeFolder {
        prefixes.extend(placed_paths(plan));
        exact.push(stem.to_owned());
    } else {
        prefixes.push(stem.to_owned());
    }
    (prefixes, exact)
}

/// The paths a promotion places, the ones it prepares and notes: the target
/// for a file and a new folder, and each entry in the stem for a merge.
fn placed_paths(plan: &PromotionPlan) -> Vec<String> {
    match (plan.mode(), plan.stem_path()) {
        (PromotionMode::MergeFolder, Some(stem)) => plan
            .top_entries()
            .iter()
            .map(|entry| format!("{stem}/{entry}"))
            .collect(),
        _ => vec![plan.target_path().to_owned()],
    }
}

/// The folders a promotion builds on, spelled as provisional folders are:
/// each folder from the top down to the one that holds the target, the
/// root aside, and for a merge the stem it places into.
fn built_on(plan: &PromotionPlan) -> Vec<String> {
    let mut folders = folders_down_to(plan.parent_path());
    if plan.mode() == PromotionMode::MergeFolder {
        folders.extend(plan.stem_path().map(str::to_owned));
    }
    folders
}

/// Each folder from the top down to `parent`, the root aside.
fn folders_down_to(parent: &str) -> Vec<String> {
    let mut folders: Vec<String> = parent
        .match_indices('/')
        .map(|(at, _)| parent[..at].to_owned())
        .collect();
    if !parent.is_empty() {
        folders.push(parent.to_owned());
    }
    folders
}

/// Whether the folder that holds the plan's target changed since the plan,
/// asked once a look under it failed, to tell a change from a failure of
/// the disk: opened again as the plan opened it, the folder answers
/// `WriteConflict` with no time ([`PromotionPlan::verify_target_parent`]).
/// Any other answer, the folder standing or an open that failed otherwise,
/// is no, and the failed look's own error stands.
fn target_folder_changed(workspace: &chan_workspace::Workspace, plan: &PromotionPlan) -> bool {
    matches!(
        plan.verify_target_parent(workspace),
        Err(ChanError::WriteConflict {
            current_mtime_ns: None
        })
    )
}

/// Whether the folder a merge places into is no longer a folder at its
/// name: gone, a file, a link or a special file. A look that fails, and
/// any other mode, answer no.
fn merge_stem_changed(workspace: &chan_workspace::Workspace, plan: &PromotionPlan) -> bool {
    plan.mode() == PromotionMode::MergeFolder
        && matches!(
            workspace.classify_workspace_path(plan.target_path()),
            Ok(WorkspacePath::Missing | WorkspacePath::Regular(_) | WorkspacePath::Special(_))
        )
}

/// What a promotion looks at and prepares under its admission, in order,
/// the first refusal ending it: a close of the editors under way before
/// any session can be changed, then one look on the
/// blocking pool under a share of the lease, at the requested name in the
/// folder modes, which must be free, and at the folders above it, which
/// must all be there and still be folders, the provisional folders marked
/// before it and asked after it, so that a folder a streamed write may
/// still take back answers busy; then the held paths the promotion places
/// at, prepared for what lands there: a file's target alone, and for a
/// folder each held path at or under what it places. A preparation that
/// fails is answered by [`preparation_refusal`]. The look's job takes the
/// plan and hands it back, and so does this.
async fn look_and_prepare(
    state: &AppState,
    workspace: &Arc<chan_workspace::Workspace>,
    plan: PromotionPlan,
    admitted: &Admitted,
) -> Result<PromotionPlan, Response> {
    let paths = &admitted.paths;
    if editors_closing(state) {
        return Err(editors_frozen_response(PROMOTION));
    }
    let mark = state.workspace.provisional.mark();
    let looked = run_blocking("look at a promotion's names", {
        let (workspace, cover) = (Arc::clone(workspace), paths.lease.share());
        move || {
            #[cfg(test)]
            promotion_step::run(
                workspace.root(),
                plan.requested_path(),
                promotion_step::Step::Names,
            );
            let looked = look_at_names(&workspace, &plan);
            drop(cover);
            (plan, looked)
        }
    })
    .await;
    let (plan, looked) = match looked {
        Ok(looked) => looked,
        Err(failed) => return Err(failed.into_response()),
    };
    let (requested_free, folders) = match looked {
        Ok(Names::Looked(requested_free, folders)) => (requested_free, folders),
        Ok(Names::FolderChanged) => {
            let target = plan.target_path();
            return Err(path_changed(target, changed_after_planned(target)));
        }
        Err(error) => return Err(err_from(&error)),
    };
    if !requested_free {
        let requested = plan.requested_path().to_owned();
        return Err(err_from(&ChanError::PathAlreadyExists(requested)));
    }
    if !folders.missing.is_empty() {
        let target = plan.target_path();
        return Err(path_changed(target, changed_after_planned(target)));
    }
    if !state
        .workspace
        .provisional
        .settled_since(mark, &built_on(&plan))
    {
        return Err(path_busy_response());
    }
    #[cfg(test)]
    promotion_step::run(
        workspace.root(),
        plan.requested_path(),
        promotion_step::Step::Prepare,
    );
    let folder_mode = plan.mode() != PromotionMode::File;
    let placed = placed_paths(&plan);
    for key in &paths.keys {
        // Nothing lands below a file: what the admission holds there is
        // history that a refused promotion must leave as it is.
        let prepared = if folder_mode {
            placed
                .iter()
                .any(|prefix| crate::path_gate::under(key, prefix))
        } else {
            key == plan.target_path()
        };
        if !prepared {
            continue;
        }
        match state
            .workspace
            .prepare_destination(key, workspace, &paths.lease)
            .await
        {
            Ok(Destination::Ready) => {}
            Ok(Destination::Occupied) => {
                let error = crate::path_gate::doc_sessions::DocRegistry::removal_unsettled();
                return Err(preparation_refusal(workspace, plan, &paths.lease, error).await);
            }
            Ok(Destination::Frozen) => return Err(editors_frozen_response(PROMOTION)),
            Err(Refused::Failed(error)) => {
                return Err(preparation_refusal(workspace, plan, &paths.lease, error).await)
            }
            Err(refused) => return Err(super::files::destination_refusal(refused)),
        }
    }
    Ok(plan)
}

/// The answer to a preparation that failed with `error`, after a look on
/// the blocking pool under a share of `lease`: the folder that holds the
/// target changed since the plan ([`target_folder_changed`]), or for a
/// merge the folder it places into ([`merge_stem_changed`]), is
/// `path_changed` naming the target; anything else is `error` itself, a
/// taken name's 409 and a refused permission among them.
async fn preparation_refusal(
    workspace: &Arc<chan_workspace::Workspace>,
    plan: PromotionPlan,
    lease: &Lease,
    error: ChanError,
) -> Response {
    let target = plan.target_path().to_owned();
    let changed = run_blocking("look at a promotion's folders", {
        let (workspace, cover) = (Arc::clone(workspace), lease.share());
        move || {
            let changed =
                target_folder_changed(&workspace, &plan) || merge_stem_changed(&workspace, &plan);
            drop(cover);
            changed
        }
    })
    .await;
    match changed {
        Ok(true) => path_changed(&target, changed_after_planned(&target)),
        Ok(false) => err_from(&error),
        Err(failed) => failed.into_response(),
    }
}

/// What a promotion's look at its names found.
enum Names {
    /// Whether the requested name is free, and the folders above it.
    Looked(bool, chan_workspace::MissingFolders),
    /// The folder that holds the target changed since the plan
    /// ([`target_folder_changed`]).
    FolderChanged,
}

/// Whether the requested name is free, looked at in the folder modes only,
/// where nothing lands at it; and the folders above it, down to the one
/// that holds the target. A look that fails where that folder changed
/// since the plan ([`target_folder_changed`]) is that change.
fn look_at_names(
    workspace: &chan_workspace::Workspace,
    plan: &PromotionPlan,
) -> chan_workspace::Result<Names> {
    let requested = plan.requested_path();
    let look = || -> chan_workspace::Result<Names> {
        let requested_free = plan.mode() == PromotionMode::File
            || matches!(
                workspace.classify_workspace_path(requested)?,
                WorkspacePath::Missing
            );
        let folders = workspace.missing_folders(requested)?;
        Ok(Names::Looked(requested_free, folders))
    };
    match look() {
        Err(_) if target_folder_changed(workspace, plan) => Ok(Names::FolderChanged),
        looked => looked,
    }
}

/// A promotion of a draft of one file, admitted and prepared.
struct FilePublication {
    admitted: Admitted,
    plan: PromotionPlan,
    publish: PublishJob,
}

impl FilePublication {
    /// Stage, publish and settle the draft by one job on the blocking pool,
    /// which holds a share of the admission's lease, the lifecycle and the
    /// plan ([`PublishJob::run_file`]); then let the admission go whole. The
    /// admission is never turned, so the target's key is held throughout.
    async fn run(self) -> Response {
        let Self {
            admitted: Admitted { lifecycle, paths },
            plan,
            publish,
        } = self;
        let cover = paths.lease.share();
        let published = run_blocking("publish promotion", move || {
            publish.run_file(plan, lifecycle, cover)
        })
        .await;
        drop(paths);
        published.unwrap_or_else(IntoResponse::into_response)
    }
}

/// A folder promotion's draft and plan with its fenced admission and the
/// workspace the promotion works in, the one value its staging takes,
/// declared in the order it is let go: the lifecycle, which reopens the
/// draft, before the fences fall, and its share of the workspace last.
struct PreparedPromotion {
    lifecycle: DraftLifecycle,
    plan: PromotionPlan,
    fenced: FencedPaths,
    workspace: Arc<chan_workspace::Workspace>,
}

/// A folder promotion parked with its stage, declared in the order it is
/// let go: the lifecycle, then the stage, removed, then the fences.
struct HeldPromotion {
    lifecycle: DraftLifecycle,
    staged: StageSlot,
    fenced: FencedPaths,
}

/// What a folder promotion's lane job parks. The value goes where its last
/// share drops: in place on a lane worker, which has no runtime, and by a
/// job of the blocking pool from a runtime thread. The promotion's task
/// holds a share of its own across each claim of the job
/// ([`ParkedBulkJob::claim`]), so a claim that loses drops a share and no
/// stage.
type ParkedPromotion = Arc<DropOnPool<HeldPromotion>>;

/// A folder promotion from its won claim on, declared in the order it is
/// let go: the lease, exclusive until its native publication and then
/// shared; the lifecycle; the stage; the fences. Nothing of it goes back to
/// the lane with a lease in it ([`Self::release`]).
struct IssuedPromotion {
    exclusive: Option<ExclusiveLease>,
    shared: Option<Lease>,
    lifecycle: DraftLifecycle,
    staged: StageSlot,
    fenced: FencedPaths,
}

impl IssuedPromotion {
    /// The promotion as it goes back to its claimed lane job when the
    /// blocking pool never ran its publication: its lease let go here, the
    /// rest parked again for a lane worker to let go in order.
    fn release(self) -> ParkedPromotion {
        let Self {
            exclusive,
            shared,
            lifecycle,
            staged,
            fenced,
        } = self;
        drop(exclusive);
        drop(shared);
        Arc::new(DropOnPool::new(HeldPromotion {
            lifecycle,
            staged,
            fenced,
        }))
    }
}

/// A promotion's stage and its one owner: the stage leaves it by
/// [`Self::take`] alone, so wherever the slot goes with a stage in it, the
/// stage is removed there and then.
struct StageSlot {
    staged: Option<StagedPromotion>,
    #[cfg(test)]
    root: std::path::PathBuf,
}

impl StageSlot {
    fn take(&mut self) -> Option<StagedPromotion> {
        self.staged.take()
    }

    fn put(&mut self, staged: StagedPromotion) {
        self.staged = Some(staged);
    }

    fn get(&self) -> Option<&StagedPromotion> {
        self.staged.as_ref()
    }
}

#[cfg(test)]
impl Drop for StageSlot {
    fn drop(&mut self) {
        if let Some(staged) = &self.staged {
            promotion_step::run(
                &self.root,
                staged.plan().requested_path(),
                promotion_step::Step::Discard,
            );
        }
    }
}

/// A folder promotion's staging, on a lane worker with nothing of the path
/// gate held but its fences: the draft copied beside its target, in the
/// workspace the prepared value carries, the job's cancel asked as it
/// copies. The prepared value is never taken apart: only its plan moves
/// out, so its lifecycle and then its fences go in their order on every way
/// out of here. A stage parks the job with it; a staging refused, which
/// removed its own stage, ends the job with its error, the rest of the
/// prepared value let go here.
fn stage_held(
    prepared: PreparedPromotion,
    cancel: &BulkCancel,
) -> Staging<ParkedPromotion, ChanError> {
    #[cfg(test)]
    promotion_step::run(
        prepared.workspace.root(),
        prepared.plan.requested_path(),
        promotion_step::Step::Stage,
    );
    #[cfg(test)]
    let root = prepared.workspace.root().to_path_buf();
    let staged = prepared
        .workspace
        .stage_promotion(prepared.plan, &|| cancel.is_cancelled());
    match staged {
        Ok(staged) => Staging::Park(Arc::new(DropOnPool::new(HeldPromotion {
            lifecycle: prepared.lifecycle,
            staged: StageSlot {
                staged: Some(staged),
                #[cfg(test)]
                root,
            },
            fenced: prepared.fenced,
        }))),
        Err(error) => Staging::Done(error),
    }
}

/// A folder promotion's staging and claim. Its admission turns into its
/// fences, every job given a share of its lease having returned, and its
/// lane job stages the draft ([`stage_held`]). Parked with the stage, it
/// re-enters its sealed keys with the tree exclusive up to
/// [`PUBLISH_ADMISSIONS`] times, each a fresh admission raced against the
/// job's end, the stage and the fences kept between them. Before each, with
/// no lease held, the draft is looked at again on the blocking pool
/// ([`staged_source_unchanged`]): a draft changed since its stage removes
/// the stage and publishes nothing ([`let_parked_go`]). A job the lane
/// ended lets the parked job go with no lease held, and the last busy
/// answer removes the stage ([`expire`]). An admitted re-entry is followed
/// by the claim with no await between them ([`claim_issued`]).
async fn stage_and_claim(
    slot: ParkedBulkJob<()>,
    admitted: Admitted,
    plan: PromotionPlan,
    publish: PublishJob,
) -> Result<PromotionPublication, Response> {
    let Admitted { lifecycle, paths } = admitted;
    let prepared = PreparedPromotion {
        lifecycle,
        plan,
        fenced: paths.into_fenced(),
        workspace: Arc::clone(&publish.workspace),
    };
    let resumed = slot.resume_parking(move |(), cancel| stage_held(prepared, cancel));
    let parked = match resumed.outcome().await {
        BulkOutcome::Done(Staged::Parked(parked)) => parked,
        BulkOutcome::Done(Staged::Done(error)) => {
            return Err(staging_refusal(&error, &publish.target))
        }
        // A job that ended while it staged: the lane removed what it parked.
        _ => return Err(promotion_incomplete()),
    };
    let mut attempts = 0;
    let exclusive = loop {
        attempts += 1;
        let unchanged = staged_source_unchanged(&parked, &publish).await;
        if let Err(answer) = unchanged {
            return Err(let_parked_go(parked, &publish, answer).await);
        }
        let reentered = tokio::select! {
            biased;
            () = parked.cancelled() => {
                // The lane shut down. Its job goes with no lease held,
                // whoever holds the keys a re-entry wants.
                drop(parked);
                return Err(promotion_incomplete());
            }
            reentered = parked.staged().fenced.reenter_exclusive(Op::Create, None) => reentered,
        };
        match reentered {
            Ok(exclusive) => break exclusive,
            Err(Busy) if attempts < PUBLISH_ADMISSIONS => {}
            Err(Busy) => return Err(expire(parked, &publish).await),
        }
    };
    claim_issued(parked, exclusive, publish).map_err(|answer| *answer)
}

/// Whether the draft a parked folder promotion staged is still the one it
/// staged, looked at on the blocking pool with nothing of the path gate held
/// but the fences ([`chan_workspace::Workspace::verify_promotion_source`]).
/// The job is handed a weak reference to the parked value and never a share
/// of it, so a job the pool refuses lets nothing of the promotion go under
/// the pool's lock ([`DropOnPool`]). A change is the answer the promotion
/// gives: `path_changed` naming the target, or `draft_stale`.
async fn staged_source_unchanged(
    parked: &ParkedBulkJob<ParkedPromotion>,
    publish: &PublishJob,
) -> Result<(), Response> {
    let held = Arc::downgrade(parked.staged());
    let workspace = Arc::clone(&publish.workspace);
    #[cfg(test)]
    let records = publish.records.clone();
    let looked = run_blocking("look at a staged draft", move || {
        // The task keeps its share across this job, so the value is there.
        let Some(held) = held.upgrade() else {
            return Ok(());
        };
        let looked = held.staged.get().map_or(Ok(()), |staged| {
            let checked = workspace.verify_promotion_source(staged);
            #[cfg(test)]
            records.source_check(staged, checked.is_ok());
            checked
        });
        drop(held);
        looked
    })
    .await;
    match looked {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(publication_refusal(&error, &publish.target)),
        Err(failed) => Err(failed.into_response()),
    }
}

/// The claim of a parked folder promotion under its exclusive lease, made
/// with no await, and its issue. The task keeps a share of the parked value
/// across the claim. A claim the lane's shutdown won lets the lease go and
/// then that share, the last one, whose value goes by one job of the
/// blocking pool: the stage is removed only once the lease is gone. A claim
/// that won hands back the lane's share, and the task's own becomes the
/// value's holder, which joins the lease in one value, the lease first,
/// before anything is dispatched.
fn claim_issued(
    parked: ParkedBulkJob<ParkedPromotion>,
    exclusive: ExclusiveLease,
    publish: PublishJob,
) -> Result<PromotionPublication, Box<Response>> {
    let keep = Arc::clone(parked.staged());
    #[cfg(test)]
    promotion_step::run(
        publish.workspace.root(),
        &publish.requested,
        promotion_step::Step::Claim,
    );
    let mut claimed = match parked.claim::<Infallible>() {
        Ok(claimed) => claimed,
        Err(_) => {
            #[cfg(test)]
            promotion_step::run(
                publish.workspace.root(),
                &publish.requested,
                promotion_step::Step::ClaimLost,
            );
            drop(exclusive);
            #[cfg(test)]
            promotion_step::run(
                publish.workspace.root(),
                &publish.requested,
                promotion_step::Step::ClaimLost,
            );
            drop(keep);
            return Err(Box::new(promotion_incomplete()));
        }
    };
    drop(claimed.take_staged());
    let Some(holder) = Arc::into_inner(keep) else {
        drop(exclusive);
        return Err(Box::new(promotion_incomplete()));
    };
    let HeldPromotion {
        lifecycle,
        staged,
        fenced,
    } = holder.into_inner();
    let issued = DropOnPool::new(IssuedPromotion {
        exclusive: Some(exclusive),
        shared: None,
        lifecycle,
        staged,
        fenced,
    });
    Ok(PromotionPublication {
        claimed,
        issued,
        publish,
    })
}

/// A folder promotion busy at its last re-entry, let go ([`let_parked_go`])
/// with `path_busy`.
async fn expire(parked: ParkedBulkJob<ParkedPromotion>, publish: &PublishJob) -> Response {
    let_parked_go(parked, publish, path_busy_response()).await
}

/// A parked folder promotion that publishes nothing: claimed as a
/// publication is, with no lease held, and its stage removed by one job of
/// the blocking pool, the lifecycle let go first and the fences last; a job
/// the pool never ran gives the value back to the claimed lane job, whose
/// worker lets it go in its order. Then `answer`, and the claimed job,
/// holding nothing staged, lets its slot go. A claim the lane's shutdown
/// won lets the task's share go, the value with it, and the promotion did
/// not complete.
async fn let_parked_go(
    parked: ParkedBulkJob<ParkedPromotion>,
    publish: &PublishJob,
    answer: Response,
) -> Response {
    let keep = Arc::clone(parked.staged());
    let mut claimed = match parked.claim::<Infallible>() {
        Ok(claimed) => claimed,
        Err(_) => {
            drop(keep);
            return promotion_incomplete();
        }
    };
    drop(claimed.take_staged());
    if let Some(holder) = Arc::into_inner(keep) {
        let workspace = Arc::clone(&publish.workspace);
        let discarded = holder
            .into_pool_job("discard promotion", move |mut held: HeldPromotion| {
                drop(held.lifecycle);
                if let Some(staged) = held.staged.take() {
                    discard_stage(&workspace, staged);
                }
                drop(held.fenced);
            })
            .await;
        if let Err(PoolJobFailed {
            held: Some(holder), ..
        }) = discarded
        {
            claimed.put_back(Arc::new(holder));
        }
    }
    drop(claimed);
    answer
}

/// What a folder promotion's publication job runs, given the promotion
/// ([`PublishJob::run_folder`]).
type IssueJob = Box<dyn FnOnce(IssuedPromotion) -> Response + Send>;

/// A folder promotion claimed under its exclusive lease: the claimed lane
/// job, with its slot; the issued value, the lease first in it; and what
/// its publication works with, which holds no lease.
struct PromotionPublication {
    claimed: ClaimedBulkJob<ParkedPromotion>,
    issued: DropOnPool<IssuedPromotion>,
    publish: PublishJob,
}

impl PromotionPublication {
    /// The claimed lane job, the issued value and the job the blocking pool
    /// is handed beside it, which captures no lease.
    fn into_parts(
        self,
    ) -> (
        ClaimedBulkJob<ParkedPromotion>,
        DropOnPool<IssuedPromotion>,
        IssueJob,
    ) {
        let Self {
            claimed,
            issued,
            publish,
        } = self;
        (
            claimed,
            issued,
            Box::new(move |issued| publish.run_folder(issued)),
        )
    }

    /// Publish the promotion by one job of the blocking pool and answer it;
    /// then let the claimed lane job go, which a lane worker releases. The
    /// pool's slot holds the issued value and then the job, so a slot the
    /// pool drops unrun lets the lease go first. A job the pool never ran,
    /// on a runtime that has begun its shutdown, gives the value back: its
    /// lease is let go here, the rest goes back into the claimed job for a
    /// lane worker to let go in order, and the answer is a task that did
    /// not return.
    async fn run(self) -> Response {
        let (mut claimed, issued, job) = self.into_parts();
        let published = issued.into_pool_job("publish promotion", job).await;
        let answer = match published {
            Ok(answer) => answer,
            Err(PoolJobFailed { failed, held }) => {
                if let Some(held) = held {
                    claimed.put_back(held.into_inner().release());
                }
                failed.into_response()
            }
        };
        drop(claimed);
        answer
    }
}

/// What a promotion's publication works with beside what it holds, all of
/// it captured by its job and none of it a lease: the tenant, the
/// workspace, the prefixes its admission claimed, the paths it notes, its
/// requested name and its target, the draft's tagged source and the
/// requesting window; and, in tests, where the promotion's records are
/// written.
struct PublishJob {
    state: Arc<AppState>,
    workspace: Arc<chan_workspace::Workspace>,
    prefixes: Vec<String>,
    noted: Vec<String>,
    requested: String,
    target: String,
    source: FileIdentity,
    source_w: Option<String>,
    #[cfg(test)]
    records: Records,
}

impl PublishJob {
    fn new(
        state: Arc<AppState>,
        workspace: Arc<chan_workspace::Workspace>,
        plan: &PromotionPlan,
        source: FileIdentity,
        asker: Asker,
    ) -> Self {
        Self {
            state,
            workspace,
            prefixes: promotion_keys(plan).0,
            noted: placed_paths(plan),
            requested: plan.requested_path().to_owned(),
            target: plan.target_path().to_owned(),
            source,
            source_w: asker.window,
            #[cfg(test)]
            records: asker.records,
        }
    }

    /// A draft of one file, under `cover`, a share of its admission's lease:
    /// staged as one temporary file beside its target; a close of the
    /// editors looked at right before the write; the draft looked at again,
    /// a draft changed since its stage publishing nothing; the target noted
    /// for the requesting window and published; then settled, retired and
    /// announced. The stage is discarded under the share where nothing is
    /// published.
    fn run_file(
        self,
        plan: PromotionPlan,
        mut lifecycle: DraftLifecycle,
        cover: Lease,
    ) -> Response {
        let staged = match self.workspace.stage_promotion(plan, &|| false) {
            Ok(staged) => staged,
            Err(error) => {
                drop(lifecycle);
                drop(cover);
                return staging_refusal(&error, &self.target);
            }
        };
        #[cfg(test)]
        promotion_step::run(
            self.workspace.root(),
            &self.requested,
            promotion_step::Step::Issue,
        );
        if editors_closing(&self.state) {
            drop(lifecycle);
            discard_stage(&self.workspace, staged);
            drop(cover);
            return editors_frozen_response(PROMOTION);
        }
        let checked = self.workspace.verify_promotion_source(&staged);
        #[cfg(test)]
        self.records.source_check(&staged, checked.is_ok());
        if let Err(error) = checked {
            drop(lifecycle);
            discard_stage(&self.workspace, staged);
            drop(cover);
            return publication_refusal(&error, &self.target);
        }
        let notes = self.reserve();
        let published = match self
            .workspace
            .publish_promotion(staged, PublishArm::AllowFallback)
        {
            Ok(published) => published,
            Err(refusal) => {
                let (error, staged) = self.refused_parts(refusal);
                drop(lifecycle);
                discard_stage(&self.workspace, staged);
                self.cancel(notes);
                drop(cover);
                return publication_refusal(&error, &self.target);
            }
        };
        let settled = self.settle_and_retire(published, &mut lifecycle, notes);
        drop(cover);
        drop(lifecycle);
        match settled {
            Ok(report) => self.announce(report),
            Err(answer) => *answer,
        }
    }

    /// A folder promotion's publication, on the blocking pool, under its
    /// exclusive lease until its native publication. In order: a close of
    /// the editors; the tenant's inventory under the claimed prefixes, which
    /// must still be among the sealed keys, so that a document or drawing
    /// opened under them since the seal refuses; the requested name, which
    /// must still be free; the notes; the native publication, one rename for
    /// a new folder and one placement per top-level entry for a merge, a
    /// merge refused at a later entry taking back what it placed before it
    /// where each is still the one placed. A filesystem without the native
    /// rename turns the lease shared, looks at the close and the requested
    /// name again and publishes by the fallback. Each way out spells its
    /// release: a publication settles, retires the draft and announces it
    /// with its lease let go, the fences last; anything else lets the
    /// promotion go ([`Self::let_go`]).
    fn run_folder(self, mut issued: IssuedPromotion) -> Response {
        #[cfg(test)]
        promotion_step::run(
            self.workspace.root(),
            &self.requested,
            promotion_step::Step::Issue,
        );
        if editors_closing(&self.state) {
            return self.let_go(issued, Vec::new(), editors_frozen_response(PROMOTION));
        }
        match self
            .state
            .workspace
            .inventory_stands(&self.prefixes, issued.fenced.sealed_keys())
        {
            Ok(true) => {}
            Ok(false) => return self.let_go(issued, Vec::new(), self.opened_under_target()),
            Err(error) => return self.let_go(issued, Vec::new(), err_from(&error)),
        }
        if let Err(taken) = self.requested_name_free(issued.staged.get()) {
            return self.let_go(issued, Vec::new(), *taken);
        }
        let notes = self.reserve();
        let Some(staged) = issued.staged.take() else {
            return self.let_go(issued, notes, promotion_incomplete());
        };
        let published = match self
            .workspace
            .publish_promotion(staged, PublishArm::NativeOnly)
        {
            Ok(published) => published,
            Err(PromotionRefusal::NeedsShared(staged)) => {
                issued.staged.put(staged);
                if let Some(exclusive) = issued.exclusive.take() {
                    issued.shared = Some(exclusive.downgrade());
                }
                #[cfg(test)]
                promotion_step::run(
                    self.workspace.root(),
                    &self.requested,
                    promotion_step::Step::Fallback,
                );
                if editors_closing(&self.state) {
                    return self.let_go(issued, notes, editors_frozen_response(PROMOTION));
                }
                if let Err(taken) = self.requested_name_free(issued.staged.get()) {
                    return self.let_go(issued, notes, *taken);
                }
                let Some(staged) = issued.staged.take() else {
                    return self.let_go(issued, notes, promotion_incomplete());
                };
                match self
                    .workspace
                    .publish_promotion(staged, PublishArm::AllowFallback)
                {
                    Ok(published) => published,
                    Err(refusal) => {
                        let (error, staged) = self.refused_parts(refusal);
                        issued.staged.put(staged);
                        let answer = publication_refusal(&error, &self.target);
                        return self.let_go(issued, notes, answer);
                    }
                }
            }
            Err(PromotionRefusal::Failed { error, staged }) => {
                issued.staged.put(staged);
                let answer = publication_refusal(&error, &self.target);
                return self.let_go(issued, notes, answer);
            }
        };
        // A fallback's publication turned the lease shared already.
        if let Some(exclusive) = issued.exclusive.take() {
            issued.shared = Some(exclusive.downgrade());
        }
        let settled = self.settle_and_retire(published, &mut issued.lifecycle, notes);
        drop(issued.shared.take());
        drop(issued.lifecycle);
        let answer = match settled {
            Ok(report) => self.announce(report),
            Err(answer) => *answer,
        };
        drop(issued.fenced);
        answer
    }

    /// Let a folder promotion go with nothing of it left published, on this
    /// thread, in a promotion's order: the lease, exclusive or shared; the
    /// lifecycle, which reopens the draft; the stage, removed here; the
    /// notes taken for it; the fences last. A refused merge took back the
    /// entries it had placed only where each was still the one placed: an
    /// entry another writer changed since stays as found, and its note goes
    /// with the rest. Answers `answer`.
    fn let_go(
        &self,
        mut issued: IssuedPromotion,
        notes: Vec<SelfWriteReservation>,
        answer: Response,
    ) -> Response {
        drop(issued.exclusive.take());
        drop(issued.shared.take());
        drop(issued.lifecycle);
        if let Some(staged) = issued.staged.take() {
            discard_stage(&self.workspace, staged);
        }
        self.cancel(notes);
        drop(issued.fenced);
        answer
    }

    /// Make a publication final and retire its draft. A settle that fails
    /// took back what it placed where it could, so its notes are cancelled.
    /// A retirement that fails leaves the target published and durable, so
    /// its notes are kept; the draft is left as found and its lifecycle
    /// reopens when the caller lets it go. So does a retirement that finds
    /// the draft changed since its stage and keeps it live: nothing is
    /// announced, and the answer names the target published and the draft
    /// kept ([`kept_after_publication`]).
    fn settle_and_retire(
        &self,
        published: PublishedPromotion,
        lifecycle: &mut DraftLifecycle,
        notes: Vec<SelfWriteReservation>,
    ) -> Result<DraftPromoteReport, Box<Response>> {
        let settled = match self.workspace.settle_promotion(published) {
            Ok(settled) => settled,
            Err(error) => {
                self.cancel(notes);
                return Err(Box::new(drift_or(
                    &error,
                    &self.target,
                    changed_before_final,
                )));
            }
        };
        let retired = self.workspace.retire_promoted_draft(settled);
        #[cfg(test)]
        self.records.retirement(lifecycle, &retired);
        match retired.map_err(|error| Box::new(err_from(&error)))? {
            PromotionRetirement::Retired(report) => {
                lifecycle.retire();
                Ok(report)
            }
            PromotionRetirement::KeptChanged { report, kept_name } => {
                Err(Box::new(kept_after_publication(&report, &kept_name)))
            }
        }
    }

    /// Announce a promoted draft and answer it.
    fn announce(self, report: DraftPromoteReport) -> Response {
        let primary = FileIdentity::workspace(report.primary_path.clone());
        #[cfg(test)]
        crate::routes::announce_hold::after_store(self.source_w.as_deref());
        let event = draft_event(
            "promoted",
            self.source,
            Some(primary.clone()),
            self.source_w.as_deref(),
        );
        let _ = self.state.events_tx.send(event);
        Json(TaggedDraftPromoteResponse {
            base: DraftPromoteResponse {
                path: report.primary_path,
                name: report.name,
                mode: promote_mode_label(report.mode),
            },
            target: report.target_path,
            primary,
        })
        .into_response()
    }

    /// Whether the requested name is still free. The claim keeps chan's
    /// writers off it, so what this finds there is another program's. A
    /// look that fails where the folder that holds the target changed since
    /// the plan of `staged` is that change ([`target_folder_changed`]).
    fn requested_name_free(&self, staged: Option<&StagedPromotion>) -> Result<(), Box<Response>> {
        match self.workspace.classify_workspace_path(&self.requested) {
            Ok(WorkspacePath::Missing) => Ok(()),
            Ok(_) => {
                let taken = ChanError::PathAlreadyExists(self.requested.clone());
                Err(Box::new(err_from(&taken)))
            }
            Err(_)
                if staged.is_some_and(|staged| {
                    target_folder_changed(&self.workspace, staged.plan())
                }) =>
            {
                let target = &self.target;
                Err(Box::new(path_changed(
                    target,
                    changed_after_planned(target),
                )))
            }
            Err(error) => Err(Box::new(err_from(&error))),
        }
    }

    /// Note each path the promotion places for the requesting window.
    fn reserve(&self) -> Vec<SelfWriteReservation> {
        let source_w = self.source_w.as_deref();
        self.noted
            .iter()
            .map(|path| self.state.self_writes.reserve_from(path, source_w))
            .collect()
    }

    fn cancel(&self, notes: Vec<SelfWriteReservation>) {
        for note in notes {
            self.state.self_writes.cancel(note);
        }
    }

    /// The error and the stage of a refused publication, which left nothing
    /// of its own placed but what a merge could not take back: an entry
    /// another writer changed since it was placed stays as found. A
    /// fallback that cannot place is as the whole promotion answers it.
    fn refused_parts(&self, refusal: PromotionRefusal) -> (ChanError, StagedPromotion) {
        match refusal {
            PromotionRefusal::Failed { error, staged } => (error, staged),
            PromotionRefusal::NeedsShared(staged) => {
                let path = self.workspace.root().join(&self.target);
                (ChanError::NoReplaceUnsupported { path }, staged)
            }
        }
    }

    /// The refusal of a folder promotion under whose target a document or
    /// drawing was opened since its admission was sealed.
    fn opened_under_target(&self) -> Response {
        let target = &self.target;
        path_changed(
            target,
            format!(
                "nothing was promoted: a document or drawing was opened under {target} after \
                 the promotion was planned"
            ),
        )
    }
}

/// Remove a stage that is not going to be published, where blocking is
/// allowed; one that could not be removed is logged.
fn discard_stage(workspace: &chan_workspace::Workspace, staged: StagedPromotion) {
    #[cfg(test)]
    promotion_step::run(
        workspace.root(),
        staged.plan().requested_path(),
        promotion_step::Step::Discard,
    );
    if let Err(error) = workspace.discard_promotion(staged) {
        tracing::warn!(%error, "a promotion's stage was not removed");
    }
}

fn stale_draft(name: &str) -> ChanError {
    ChanError::StaleDraft {
        name: name.to_owned(),
    }
}

fn busy_draft(name: &str) -> ChanError {
    ChanError::BusyDraft {
        name: name.to_owned(),
    }
}

fn promotion_incomplete() -> Response {
    err(StatusCode::SERVICE_UNAVAILABLE, PROMOTION_INCOMPLETE.into())
}

/// 409 `path_changed` naming `path`, with no `Retry-After`: what the
/// promotion looked at changed on disk, which sending it again as it was
/// does not mend.
fn path_changed(path: &str, error: String) -> Response {
    err_code(
        StatusCode::CONFLICT,
        error,
        "path_changed",
        serde_json::json!({ "paths": [path] }),
    )
}

/// The answer to an error of a promotion's call of the workspace: a change
/// on disk since the plan (`WriteConflict` with no time) is
/// [`path_changed`] naming `path` in `words`; anything else is answered as
/// itself.
fn drift_or(error: &ChanError, path: &str, words: fn(&str) -> String) -> Response {
    match error {
        ChanError::WriteConflict {
            current_mtime_ns: None,
        } => path_changed(path, words(path)),
        error => err_from(error),
    }
}

/// [`drift_or`] for the plan, which can meet a change before it has a
/// target: it names the requested path, the payload's target spelled as a
/// key where it is a valid path and as sent otherwise.
fn planning_refusal(error: &ChanError, target: &str) -> Response {
    let path = match chan_workspace::fs_ops::validate_rel(target) {
        Ok(rel) => chan_workspace::fs_ops::rel_path_text(&rel),
        Err(_) => target.to_owned(),
    };
    drift_or(error, &path, changed_while_planned)
}

/// The answer to a staging refused: a job the lane ended did not complete.
fn staging_refusal(error: &ChanError, target: &str) -> Response {
    match error {
        ChanError::Cancelled => promotion_incomplete(),
        error => drift_or(error, target, changed_after_planned),
    }
}

fn publication_refusal(error: &ChanError, target: &str) -> Response {
    drift_or(error, target, changed_after_planned)
}

fn changed_while_planned(path: &str) -> String {
    format!(
        "nothing was promoted: {path}, the folder that holds it or the draft changed while the \
         promotion was planned"
    )
}

fn changed_after_planned(path: &str) -> String {
    format!(
        "nothing was promoted: {path}, the folder that holds it or the draft changed after the \
         promotion was planned"
    )
}

/// 409 `draft_changed_after_publish`: the target is published and the
/// draft, changed since its stage, was kept live under `kept_name` rather
/// than retired.
fn kept_after_publication(report: &DraftPromoteReport, kept_name: &str) -> Response {
    let target = &report.target_path;
    err_code(
        StatusCode::CONFLICT,
        format!("saved to {target}, but draft {kept_name} changed before retirement and was kept"),
        "draft_changed_after_publish",
        serde_json::json!({
            "paths": [target],
            "target": target,
            "primary": report.primary_path,
            "draft": kept_name,
        }),
    )
}

fn changed_before_final(path: &str) -> String {
    format!(
        "the promotion was not completed: {path} changed before it was final; what it had placed \
         was taken back where it could be; anything else stays as found and is logged"
    )
}

/// A test's steps at a promotion's seams, keyed by the workspace's root and
/// the requested path, each run at every reach until its guard drops: for a
/// fault, a look or a hold there.
#[cfg(test)]
mod promotion_step {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, LazyLock, Mutex, PoisonError};

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(super) enum Step {
        /// In the plan's job, between its look at the marker and its look
        /// at the payload's file.
        Looked,
        /// In the job that looks at the requested name and the folders
        /// above it under the admission, before it looks.
        Names,
        /// On the task, once that look found the names as planned, before
        /// the held paths are prepared.
        Prepare,
        /// On the lane worker, before the stage is made.
        Stage,
        /// On the task, between an admitted re-entry and the claim.
        Claim,
        /// On the task, after a claim that lost: before the lease is let
        /// go, and again between that and the task's share of the parked
        /// value.
        ClaimLost,
        /// In the publication's job, before its look at the editors' close.
        Issue,
        /// In the publication's job, once a native refusal turned the lease
        /// shared.
        Fallback,
        /// Wherever a stage is let go, by a call or by its slot's drop,
        /// right before.
        Discard,
    }

    type Key = (PathBuf, String, Step);
    type Hook = Arc<dyn Fn() + Send + Sync>;

    static STEPS: LazyLock<Mutex<HashMap<Key, Hook>>> = LazyLock::new(Default::default);

    /// Ends its step when dropped.
    pub(super) struct Guard(Key);

    impl Drop for Guard {
        fn drop(&mut self) {
            STEPS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `hook` at `step` of every promotion of `requested` under `root`
    /// until the guard drops.
    pub(super) fn set(
        root: &Path,
        requested: &str,
        step: Step,
        hook: impl Fn() + Send + Sync + 'static,
    ) -> Guard {
        let key = (root.to_path_buf(), requested.to_owned(), step);
        STEPS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), Arc::new(hook));
        Guard(key)
    }

    pub(super) fn run(root: &Path, requested: &str, step: Step) {
        let hook = STEPS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(root.to_path_buf(), requested.to_owned(), step))
            .cloned();
        if let Some(hook) = hook {
            hook();
        }
    }
}

#[cfg(test)]
#[path = "drafts_publish_tests.rs"]
mod publish_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_workspace() -> (TempDir, TempDir, std::sync::Arc<chan_workspace::Workspace>) {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        (cfg, root, workspace)
    }

    /// The judge of work a test runs with no operation around it: no gate
    /// stands before its writes.
    fn unjudged() -> Result<(), OpRefused> {
        Ok(())
    }

    static COLLIDE_NEXT_NAME: Mutex<Vec<std::path::PathBuf>> = Mutex::new(Vec::new());

    pub(super) fn collide_next_name(workspace: &chan_workspace::Workspace, name: &str) {
        let mut pending = COLLIDE_NEXT_NAME.lock().unwrap();
        if let Some(index) = pending.iter().position(|root| root == workspace.root()) {
            pending.swap_remove(index);
            workspace.create_draft_dir(name).unwrap();
            let id = workspace.draft_id(name).unwrap();
            workspace
                .draft_files()
                .unwrap()
                .create_text_new(&format!("{name}/draft.md"), &id, "# occupied\n")
                .unwrap();
        }
    }

    #[tokio::test]
    async fn draft_collision_retries_workspace_note() {
        assert_collision_retry("/api/drafts/new", "draft.md", NEW_DRAFT_CONTENT).await;
    }

    #[tokio::test]
    async fn draft_collision_retries_workspace_diagram() {
        assert_collision_retry(
            "/api/diagrams/new",
            "untitled-1.excalidraw",
            NEW_DIAGRAM_CONTENT,
        )
        .await;
    }

    async fn assert_collision_retry(uri: &str, leaf: &str, seed: &str) {
        let app = route_test_app();
        let workspace = app.state.workspace.test_workspace().unwrap();
        COLLIDE_NEXT_NAME
            .lock()
            .unwrap()
            .push(workspace.root().to_path_buf());
        let response = crate::router(app.state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["name"], "untitled-1");
        let occupied_id = workspace.draft_id("untitled").unwrap();
        assert_eq!(
            workspace
                .draft_files()
                .unwrap()
                .read_text_with_stat("untitled/draft.md", &occupied_id)
                .unwrap()
                .0,
            "# occupied\n"
        );
        let id = workspace.draft_id("untitled-1").unwrap();
        assert_eq!(
            workspace
                .draft_files()
                .unwrap()
                .read_text_with_stat(&format!("untitled-1/{leaf}"), &id)
                .unwrap()
                .0,
            seed
        );
    }

    #[test]
    fn create_draft_sync_seeds_title() {
        let (_cfg, _root, workspace) = make_workspace();

        let (name, _) = create_draft_sync(&workspace, NEW_DRAFT_CONTENT, unjudged).unwrap();
        let path = format!("{name}/draft.md");
        let id = workspace.draft_id(&name).unwrap();

        assert_eq!(name, "untitled");
        assert_eq!(
            workspace
                .draft_files()
                .unwrap()
                .read_text_with_stat(&path, &id)
                .unwrap()
                .0,
            NEW_DRAFT_CONTENT
        );
    }

    #[test]
    fn workspace_draft_create_seeds_only_the_sidecar() {
        let (_cfg, root, workspace) = make_workspace();

        let (name, _) = create_draft_sync(&workspace, NEW_DRAFT_CONTENT, unjudged).unwrap();

        assert_eq!(name, "untitled");
        assert_eq!(
            std::fs::read_to_string(workspace.drafts_dir().join("untitled/draft.md")).unwrap(),
            NEW_DRAFT_CONTENT
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn create_response_carries_a_tagged_draft_lifetime() {
        let app = route_test_app();
        let response = crate::router(app.state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/drafts/new")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["primary"]["root"], "draft");
        assert_eq!(body["primary"]["path"], "untitled/draft.md");
        assert!(!body["primary"]["draft_id"].as_str().unwrap().is_empty());
    }

    #[test]
    fn draft_seed_for_body_picks_the_kind() {
        // No body / no kind: the plain markdown draft (the Cmd+N path).
        assert_eq!(draft_seed_for_body(b"").unwrap(), NEW_DRAFT_CONTENT);
        assert_eq!(draft_seed_for_body(b"{}").unwrap(), NEW_DRAFT_CONTENT);
        // The slides kind seeds the deck.
        assert_eq!(
            draft_seed_for_body(br#"{"kind":"slides"}"#).unwrap(),
            NEW_SLIDES_CONTENT
        );
        // An unknown kind (and a malformed body) is refused, not defaulted.
        assert!(draft_seed_for_body(br#"{"kind":"sculpture"}"#)
            .unwrap_err()
            .contains("sculpture"));
        assert!(draft_seed_for_body(b"not json").is_err());
    }

    #[test]
    fn slides_seed_carries_the_canonical_frontmatter_block() {
        let (frontmatter, body) = NEW_SLIDES_CONTENT
            .split_once("\n\n")
            .expect("slides seed separates frontmatter from its body");
        assert_eq!(
            frontmatter,
            "---\nchan:\n  kind: slides\n  slides:\n    aspect_ratio: \"16:9\"\n    zoom_factor: 2\n---"
        );
        assert_eq!(
            body,
            "# Slide 1\n* use `@pagebreak` on empty line to create new slide\n"
        );
    }

    #[test]
    fn create_diagram_sync_seeds_a_valid_board_that_inspects_and_promotes() {
        let (_cfg, root, workspace) = make_workspace();

        let (name, path, _) = create_diagram_sync(&workspace, unjudged).unwrap();

        assert_eq!(name, "untitled");
        assert_eq!(path, "untitled/untitled.excalidraw");

        // The seed is non-empty valid JSON and classifies as editable
        // text, so the editor opens it as a board.
        let id = workspace.draft_id(&name).unwrap();
        let content = workspace
            .draft_files()
            .unwrap()
            .read_text_with_stat(&path, &id)
            .unwrap()
            .0;
        assert_eq!(content, NEW_DIAGRAM_CONTENT);
        assert!(!content.is_empty());
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(parsed["type"], "excalidraw");
        assert_eq!(
            chan_workspace::fs_ops::classify(&path),
            chan_workspace::FileClass::Text
        );

        // It is a real single-file draft: inspects cleanly (no
        // "missing draft.md" broken) and promotes to an .excalidraw file.
        let info = workspace.inspect_draft(&name).unwrap();
        assert!(!info.has_attachments);
        std::fs::create_dir_all(root.path().join("boards")).unwrap();
        let promoted = workspace
            .promote_draft(&name, "boards/diagram.excalidraw")
            .unwrap();
        assert_eq!(promoted.target_path, "boards/diagram.excalidraw");
        assert_eq!(
            std::fs::read_to_string(root.path().join("boards/diagram.excalidraw")).unwrap(),
            NEW_DIAGRAM_CONTENT
        );
    }

    #[test]
    fn inspect_draft_sync_reports_workspace_shape() {
        let (cfg, _root, workspace) = make_workspace();
        workspace.create_draft_dir("untitled-1").unwrap();
        let id = workspace.draft_id("untitled-1").unwrap();
        workspace
            .draft_files()
            .unwrap()
            .create_text_new("untitled-1/draft.md", &id, "# draft\n")
            .unwrap();
        workspace
            .draft_files()
            .unwrap()
            .create_bytes("untitled-1/pasted.png", &id, &[1, 2, 3])
            .unwrap();

        let source = FileIdentity::draft("untitled-1/draft.md".into(), id.clone());
        let library = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        let view = crate::path_gate::TenantWorkspace::test_over(library, workspace.clone())
            .read_view()
            .unwrap();
        let out = inspect_draft_sync(&view, &source).unwrap();

        assert_eq!(out.base.name, "untitled-1");
        assert_eq!(out.base.path, "untitled-1/draft.md");
        assert_eq!(out.primary.draft_id.as_deref(), Some(id.as_str()));
        assert_eq!(out.base.file_count, 2);
        assert!(out.base.has_attachments);
    }

    #[test]
    fn a_workspace_promotion_reports_its_target_path_and_mode() {
        let (_cfg, root, workspace) = make_workspace();
        std::fs::create_dir_all(root.path().join("notes")).unwrap();
        workspace.create_draft_dir("untitled-1").unwrap();
        let id = workspace.draft_id("untitled-1").unwrap();
        workspace
            .draft_files()
            .unwrap()
            .create_text_new("untitled-1/draft.md", &id, "# draft\n")
            .unwrap();

        let report = workspace
            .promote_draft("untitled-1", "notes/draft.md")
            .unwrap();

        assert_eq!(report.name, "untitled-1");
        assert_eq!(report.target_path, "notes/draft.md");
        assert_eq!(report.primary_path, "notes/draft.md");
        assert_eq!(promote_mode_label(report.mode), "file");
        assert_eq!(
            std::fs::read_to_string(root.path().join("notes/draft.md")).unwrap(),
            "# draft\n"
        );
    }

    #[test]
    fn discard_draft_sync_removes_workspace() {
        let (_cfg, _root, workspace) = make_workspace();
        workspace.create_draft_dir("untitled-1").unwrap();
        let id = workspace.draft_id("untitled-1").unwrap();
        workspace
            .draft_files()
            .unwrap()
            .create_text_new("untitled-1/draft.md", &id, "# draft\n")
            .unwrap();

        let source = FileIdentity::draft("untitled-1/draft.md".into(), id);
        discard_draft_sync(&workspace, &source, unjudged).unwrap();

        assert!(!workspace.drafts_dir().join("untitled-1").exists());
    }

    #[test]
    fn healthy_draft_discard_requires_its_current_id() {
        let (_cfg, _root, workspace) = make_workspace();
        workspace.create_draft_dir("untitled").unwrap();
        let current_id = workspace.draft_id("untitled").unwrap();
        let mut source = FileIdentity::draft("untitled/draft.md".into(), current_id.clone());
        source.draft_id = None;
        assert!(matches!(
            discard_draft_sync(&workspace, &source, unjudged),
            Err(DraftRefused::Failed(
                chan_workspace::ChanError::StaleDraft { .. }
            ))
        ));
        source.draft_id = Some("v1:wrong".into());
        assert!(matches!(
            discard_draft_sync(&workspace, &source, unjudged),
            Err(DraftRefused::Failed(
                chan_workspace::ChanError::StaleDraft { .. }
            ))
        ));
        assert_eq!(workspace.draft_id("untitled").unwrap(), current_id);
    }

    #[test]
    fn draft_autosave_loop_keeps_sidecar_cas_and_user_file_separate() {
        let (_cfg, _root, workspace) = make_workspace();
        workspace.create_dir("untitled").unwrap();
        workspace
            .write_text("untitled/draft.md", "# user file\n")
            .unwrap();
        let (name, _) = create_draft_sync(&workspace, NEW_DRAFT_CONTENT, unjudged).unwrap();
        let path = format!("{name}/draft.md");
        let id = workspace.draft_id(&name).unwrap();
        let files = workspace.draft_files().unwrap();
        let mut token_ns = files.stat(&path, &id).unwrap().mtime_ns;
        for i in 0..200 {
            let body = format!("# Draft\n\nautosave {i}\n");
            files
                .write_text_if_unchanged(&path, &id, token_ns, None, &body)
                .unwrap_or_else(|error| panic!("autosave {i} failed: {error:?}"));
            token_ns = files.stat(&path, &id).unwrap().mtime_ns;
            assert_eq!(files.read_text_with_stat(&path, &id).unwrap().0, body);
            assert_eq!(workspace.inspect_draft(&name).unwrap().file_count, 1);
        }
        assert_eq!(
            workspace.read_text("untitled/draft.md").unwrap(),
            "# user file\n"
        );
        assert!(matches!(
            files.write_text_if_unchanged(&path, &id, Some(1), None, "# stale\n"),
            Err(chan_workspace::ChanError::WriteConflict { .. })
        ));
    }

    // ---- Route-level create-draft tests --------------------------------
    //
    // These go through the real router (auth middleware + body extraction),
    // pinning the `POST /api/drafts/new` contract: no body seeds the plain
    // markdown draft, `{"kind":"slides"}` seeds the deck, an unknown kind
    // is a 400. Mirrors the route_test_app harness in routes/index.rs.

    use std::sync::Mutex;

    use axum::body::Body;
    use axum::http::{header, Request};
    use tower::ServiceExt;

    use crate::state::test_support::workspace_app_state;

    pub(super) struct RouteTestApp {
        _cfg: TempDir,
        _root: TempDir,
        pub(super) state: Arc<AppState>,
    }

    pub(super) fn route_test_app() -> RouteTestApp {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();

        let state = Arc::new(AppState {
            token: Some("secret".to_string()),
            ..workspace_app_state(lib, root.path().to_path_buf(), workspace)
        });

        RouteTestApp {
            _cfg: cfg,
            _root: root,
            state,
        }
    }

    /// POST /api/drafts/new with an optional JSON body, the way the SPA
    /// does: no body means no content-type header either.
    pub(super) async fn post_create_draft(
        router: &axum::Router,
        body: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/drafts/new")
            .header(header::AUTHORIZATION, "Bearer secret");
        let body = if let Some(b) = body {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(b.to_string())
        } else {
            Body::empty()
        };
        let response = router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    pub(super) async fn post_window_mutation(
        router: &axum::Router,
        uri: &str,
        body: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let mut request = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::AUTHORIZATION, "Bearer secret");
        let body = if let Some(body) = body {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        } else {
            Body::empty()
        };
        let response = router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, value)
    }

    pub(super) async fn get_draft_list(router: &axum::Router) -> (StatusCode, serde_json::Value) {
        let response = router
            .clone()
            .oneshot(
                Request::get("/api/drafts")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    async fn get_preflight(router: &axum::Router) -> (StatusCode, serde_json::Value) {
        let response = router
            .clone()
            .oneshot(
                Request::get("/api/preflight")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn draft_list_keeps_new_row_after_indexed_file_vanishes() {
        let app = route_test_app();
        let router = crate::router(app.state.clone());
        let workspace = app.state.workspace.test_workspace().unwrap();
        let indexer = app
            .state
            .workspace
            .test_snapshot()
            .map(|(_, indexer)| indexer)
            .unwrap();
        workspace
            .write_text("vanishing.md", "# Vanishing\n\nindexable text\n")
            .unwrap();
        let path = workspace.root().join("vanishing.md");
        let (checked_tx, checked_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let (settled_tx, settled_rx) = std::sync::mpsc::sync_channel(1);
        crate::path_gate::indexer::test_hooks::on_after_metadata(&path, move || {
            checked_tx.send(()).unwrap();
            release_rx
                .recv_timeout(std::time::Duration::from_secs(20))
                .expect("release the checked file before the test bound");
        });
        crate::path_gate::indexer::test_hooks::on_apply_settled(&path, move |result, status| {
            settled_tx.send((result, status)).unwrap();
        });

        app.state
            .index_events_tx
            .send(chan_workspace::WatchEvent::file(
                chan_workspace::WatchKind::Created,
                "vanishing.md",
                workspace.recovery_status().generation,
            ))
            .unwrap();
        tokio::task::spawn_blocking(move || {
            checked_rx.recv_timeout(std::time::Duration::from_secs(20))
        })
        .await
        .unwrap()
        .expect("indexer did not pass the file's metadata check");
        assert!(
            matches!(
                indexer.snapshot(),
                crate::path_gate::indexer::IndexStatus::Reindexing { ref file }
                    if file == "vanishing.md"
            ),
            "indexer must be held inside this file's apply"
        );

        workspace.remove("vanishing.md").unwrap();
        let (create_status, created) = post_create_draft(&router, None).await;
        let while_held = [get_draft_list(&router).await, get_draft_list(&router).await];
        release_tx.send(()).unwrap();
        let (apply_result, index_status) = tokio::task::spawn_blocking(move || {
            settled_rx.recv_timeout(std::time::Duration::from_secs(20))
        })
        .await
        .unwrap()
        .expect("indexer did not settle the vanished file's apply");
        let after_apply = [get_draft_list(&router).await, get_draft_list(&router).await];
        let (preflight_status, preflight) = get_preflight(&router).await;

        println!("apply={apply_result}; index_status={index_status:?}");
        println!("create_status={create_status}; create={created}");
        println!("preflight_status={preflight_status}; preflight={preflight}");
        for (phase, lists) in [("held", &while_held), ("settled", &after_apply)] {
            for (list_status, list) in lists {
                println!("list_{phase}_status={list_status}; list={list}");
            }
        }

        assert!(
            matches!(
                &index_status,
                crate::path_gate::indexer::IndexStatus::Idle { .. }
            ),
            "a vanished file must leave the indexer idle: {index_status:?}"
        );
        assert_eq!(
            apply_result, "Ok(Ok(SkippedMissing))",
            "the vanished file must be skipped after its successful metadata check"
        );
        assert_eq!(preflight_status, StatusCode::OK, "{preflight}");
        assert_eq!(preflight["phase"], "ready", "{preflight}");
        assert_eq!(preflight["locked"], false, "{preflight}");
        assert_eq!(create_status, StatusCode::OK, "{created}");
        assert_eq!(created["primary"]["root"], "draft");
        let id = created["primary"]["draft_id"]
            .as_str()
            .expect("created draft has a lifetime ID");
        assert!(!id.is_empty());
        for (list_status, list) in while_held.into_iter().chain(after_apply) {
            assert_eq!(list_status, StatusCode::OK, "{list}");
            assert_eq!(list["warnings"], serde_json::json!([]), "{list}");
            assert_eq!(list["drafts"].as_array().unwrap().len(), 1, "{list}");
            assert_eq!(list["drafts"][0]["primary"], created["primary"], "{list}");
            assert_eq!(list["drafts"][0]["primary"]["draft_id"], id);
        }
    }

    #[tokio::test]
    async fn draft_list_has_healthy_rows_and_broken_warning_sources() {
        let app = route_test_app();
        let router = crate::router(app.state.clone());
        let (status, healthy) = post_create_draft(&router, None).await;
        assert_eq!(status, StatusCode::OK);
        let workspace = app.state.workspace.test_workspace().unwrap();
        let id = healthy["primary"]["draft_id"].as_str().unwrap();
        workspace
            .draft_files()
            .unwrap()
            .create_bytes("untitled/image.png", id, &[1, 2, 3])
            .unwrap();
        workspace.create_draft_dir("broken").unwrap();
        std::fs::remove_file(workspace.drafts_dir().join("broken/.chan-draft-id")).unwrap();

        let (status, list) = get_draft_list(&router).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list["drafts"].as_array().unwrap().len(), 1);
        assert_eq!(list["drafts"][0]["name"], "untitled");
        assert_eq!(list["drafts"][0]["primary"], healthy["primary"]);
        assert_eq!(list["drafts"][0]["has_attachments"], true);
        assert_eq!(list["warnings"].as_array().unwrap().len(), 1);
        assert_eq!(list["warnings"][0]["kind"], "broken_draft");
        assert_eq!(list["warnings"][0]["source"]["root"], "draft");
        assert_eq!(list["warnings"][0]["source"]["path"], "broken");
        assert!(list["warnings"][0]["source"].get("draft_id").is_none());
    }

    #[tokio::test]
    async fn draft_list_keeps_the_other_row_while_one_lifecycle_is_closing() {
        let app = route_test_app();
        let router = crate::router(app.state.clone());
        let (status, first) = post_create_draft(&router, None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, second) = post_create_draft(&router, None).await;
        assert_eq!(status, StatusCode::OK);
        let workspace = app.state.workspace.test_workspace().unwrap();
        let id = first["primary"]["draft_id"].as_str().unwrap().to_owned();
        let held = workspace.pin_draft("untitled", &id).unwrap();
        let closing = workspace.clone();
        let closing_id = id.clone();
        let worker = std::thread::spawn(move || {
            let lifecycle = closing
                .begin_draft_lifecycle("untitled", &closing_id)
                .unwrap();
            drop(lifecycle);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if matches!(
                workspace.pin_draft("untitled", &id),
                Err(chan_workspace::ChanError::BusyDraft { .. })
            ) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "lifecycle did not close admission"
            );
            std::thread::yield_now();
        }
        let listed =
            tokio::time::timeout(std::time::Duration::from_secs(3), get_draft_list(&router)).await;
        drop(held);
        worker.join().unwrap();
        let (status, list) = listed.expect("draft list must answer while a row is closing");
        assert_eq!(status, StatusCode::OK);
        let rows = list["drafts"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        let busy = rows.iter().find(|row| row["name"] == "untitled").unwrap();
        assert_eq!(busy["busy"], true);
        assert_eq!(busy["primary"]["root"], "draft");
        assert_eq!(busy["primary"]["draft_id"], id);
        assert!(matches!(
            busy["primary"]["path"].as_str(),
            Some("untitled" | "untitled/draft.md")
        ));
        let healthy = rows
            .iter()
            .find(|row| row["name"] == second["name"])
            .unwrap();
        assert_eq!(healthy["busy"], false);
        assert_eq!(healthy["primary"], second["primary"]);
        assert!(list["warnings"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn draft_list_refuses_as_a_whole_when_the_workspace_root_is_missing() {
        let app = route_test_app();
        let router = crate::router(app.state.clone());
        let (status, first) = post_create_draft(&router, None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, second) = post_create_draft(&router, None).await;
        assert_eq!(status, StatusCode::OK);

        let root = app._root.path().to_path_buf();
        let gone = root.with_extension("gone");
        std::fs::rename(&root, &gone).unwrap();
        let (status, missing) = get_draft_list(&router).await;
        std::fs::rename(&gone, &root).unwrap();
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "a list whose workspace root is missing answered {missing}"
        );
        assert_eq!(missing["code"], "workspace_root_missing");

        let (status, list) = get_draft_list(&router).await;
        assert_eq!(status, StatusCode::OK);
        let rows = list["drafts"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        for created in [&first, &second] {
            assert!(
                rows.iter().any(|row| row["primary"] == created["primary"]),
                "the list lost {created} after its root returned"
            );
        }
        assert!(list["warnings"].as_array().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn draft_list_reports_a_refused_store() {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let first = lib.open_workspace(root.path()).unwrap();
        let sidecar = first.drafts_dir().to_path_buf();
        drop(first);
        std::fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(root.path(), &sidecar).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let state = Arc::new(AppState {
            token: Some("secret".to_string()),
            ..workspace_app_state(lib, root.path().to_path_buf(), workspace)
        });

        let (status, list) = get_draft_list(&crate::router(state)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(list["drafts"].as_array().unwrap().is_empty());
        assert_eq!(list["warnings"][0]["kind"], "draft_preflight_failed");
        let canonical_sidecar = sidecar
            .parent()
            .unwrap()
            .canonicalize()
            .unwrap()
            .join("Drafts");
        assert_eq!(
            list["warnings"][0]["path"],
            canonical_sidecar.to_string_lossy().as_ref()
        );
        assert!(list["warnings"][0]["source"].is_null());
    }

    #[tokio::test]
    async fn draft_terminal_paths_validate_each_tagged_file() {
        let app = route_test_app();
        let router = crate::router(app.state.clone());
        let (status, draft) = post_create_draft(&router, None).await;
        assert_eq!(status, StatusCode::OK);
        let workspace = app.state.workspace.test_workspace().unwrap();
        let id = draft["primary"]["draft_id"].as_str().unwrap();
        workspace
            .draft_files()
            .unwrap()
            .create_bytes("untitled/image.png", id, &[1, 2, 3])
            .unwrap();
        let image = serde_json::json!({"root":"draft","path":"untitled/image.png","draft_id":id});
        let request = serde_json::json!({"sources":[draft["primary"], image]}).to_string();
        let (status, paths) =
            post_window_mutation(&router, "/api/drafts/terminal-paths", Some(&request)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(paths["paths"].as_array().unwrap().len(), 2);
        assert_eq!(paths["paths"][0]["source"], draft["primary"]);
        assert_eq!(
            paths["paths"][0]["absolute_path"],
            workspace
                .drafts_dir()
                .join("untitled/draft.md")
                .to_string_lossy()
                .as_ref()
        );
        assert_eq!(paths["paths"][1]["source"], image);
        assert_eq!(
            paths["paths"][1]["absolute_path"],
            workspace
                .drafts_dir()
                .join("untitled/image.png")
                .to_string_lossy()
                .as_ref()
        );

        let invalid = [
            (
                serde_json::json!({"root":"workspace","path":"untitled/image.png","draft_id":id}),
                StatusCode::BAD_REQUEST,
                None,
            ),
            (
                serde_json::json!({"root":"draft","path":"untitled/image.png","draft_id":"old"}),
                StatusCode::CONFLICT,
                Some("draft_stale"),
            ),
            (
                serde_json::json!({"root":"draft","path":"../outside.png","draft_id":id}),
                StatusCode::BAD_REQUEST,
                None,
            ),
        ];
        for (source, expected_status, expected_code) in invalid {
            let request = serde_json::json!({"sources":[source]}).to_string();
            let (status, body) =
                post_window_mutation(&router, "/api/drafts/terminal-paths", Some(&request)).await;
            assert_eq!(status, expected_status);
            if let Some(code) = expected_code {
                assert_eq!(body["code"], code);
            }
        }
    }

    #[tokio::test]
    async fn draft_mutations_send_tagged_events_with_origin() {
        use crate::self_writes::SelfWriteOrigin;
        async fn next_draft_event(
            events: &mut tokio::sync::broadcast::Receiver<String>,
        ) -> serde_json::Value {
            loop {
                let frame = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
                    .await
                    .expect("draft event timed out")
                    .expect("draft event channel closed");
                let value: serde_json::Value = serde_json::from_str(&frame).unwrap();
                if value["type"] == "draft" {
                    return value;
                }
            }
        }
        let app = route_test_app();
        let router = crate::router(app.state.clone());
        let mut events = app.state.events_tx.subscribe();

        let (status, draft) = post_window_mutation(&router, "/api/drafts/new?w=w-1", None).await;
        assert_eq!(status, StatusCode::OK);
        let created = next_draft_event(&mut events).await;
        assert_eq!(created["event"], "created");
        assert_eq!(created["source"], draft["primary"]);
        assert_eq!(created["source_w"], "w-1");
        assert_eq!(
            app.state.self_writes.origin("untitled/draft.md"),
            SelfWriteOrigin::Unnoted
        );

        let discard = serde_json::json!({"source": draft["primary"]}).to_string();
        let (status, _) =
            post_window_mutation(&router, "/api/drafts/discard?w=w-1", Some(&discard)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let discarded = next_draft_event(&mut events).await;
        assert_eq!(discarded["event"], "discarded");
        assert_eq!(discarded["source"], draft["primary"]);

        let (status, diagram) =
            post_window_mutation(&router, "/api/diagrams/new?w=w-1", None).await;
        assert_eq!(status, StatusCode::OK);
        let diagram_created = next_draft_event(&mut events).await;
        assert_eq!(diagram_created["source"], diagram["primary"]);
        app.state
            .workspace
            .test_workspace()
            .unwrap()
            .create_dir("boards")
            .unwrap();
        let promote =
            serde_json::json!({"source": diagram["primary"], "target": "boards/sketch.excalidraw"})
                .to_string();
        let (status, promoted) =
            post_window_mutation(&router, "/api/drafts/promote?w=w-1", Some(&promote)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(promoted["primary"]["path"], "boards/sketch.excalidraw");
        let event = next_draft_event(&mut events).await;
        assert_eq!(event["event"], "promoted");
        assert_eq!(event["source"], diagram["primary"]);
        assert_eq!(event["destination"], promoted["primary"]);
    }

    #[tokio::test]
    async fn create_draft_route_with_slides_kind_seeds_the_slides_deck() {
        let app = route_test_app();
        let router = crate::router(app.state.clone());

        let (status, body) = post_create_draft(&router, Some(r#"{"kind":"slides"}"#)).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["name"], "untitled");
        assert_eq!(body["path"], "untitled/draft.md");
        let id = body["primary"]["draft_id"].as_str().unwrap();
        // Seeded with EXACTLY the slides content (frontmatter + heading).
        assert_eq!(
            app.state
                .workspace
                .test_workspace()
                .expect("slides draft test workspace")
                .draft_files()
                .unwrap()
                .read_text_with_stat("untitled/draft.md", id)
                .unwrap()
                .0,
            NEW_SLIDES_CONTENT
        );
    }

    #[tokio::test]
    async fn missing_kind_file_read_route_is_404() {
        let app = route_test_app();
        let response = crate::router(app.state.clone())
            .oneshot(
                Request::builder()
                    .uri("/api/fs/missing.md")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn missing_draft_inspect_is_a_stale_lifetime() {
        let app = route_test_app();
        let response = crate::router(app.state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/drafts/inspect")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"source":{"root":"draft","path":"missing/draft.md","draft_id":"old"}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["code"], "draft_stale");
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn broken_draft_can_be_discarded_without_its_marker() {
        let app = route_test_app();
        let router = crate::router(app.state.clone());
        let (status, draft) = post_create_draft(&router, None).await;
        assert_eq!(status, StatusCode::OK);
        let workspace = app.state.workspace.test_workspace().unwrap();
        std::fs::remove_file(workspace.drafts_dir().join("untitled/.chan-draft-id")).unwrap();
        let source = draft["primary"].clone();

        let inspect = serde_json::json!({"source": source}).to_string();
        let (status, _) =
            post_window_mutation(&router, "/api/drafts/inspect", Some(&inspect)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let response = router
            .clone()
            .oneshot(
                Request::get("/api/workspace")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        let info: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(info["warnings"][0]["kind"], "broken_draft");
        let source = info["warnings"][0]["source"].clone();
        assert_eq!(source["path"], "untitled");
        assert!(source.get("draft_id").is_none());
        let discard = serde_json::json!({"source": source}).to_string();
        let (status, _) =
            post_window_mutation(&router, "/api/drafts/discard", Some(&discard)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!workspace.drafts_dir().join("untitled").exists());
        assert_eq!(
            std::fs::read_dir(&workspace.paths().drafts_trash)
                .unwrap()
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn a_broken_draft_without_a_primary_can_discard_with_its_warning_identity() {
        let app = route_test_app();
        let router = crate::router(app.state.clone());
        let (status, draft) = post_create_draft(&router, None).await;
        assert_eq!(status, StatusCode::OK);
        let workspace = app.state.workspace.test_workspace().unwrap();
        std::fs::remove_file(workspace.drafts_dir().join("untitled/draft.md")).unwrap();

        let response = router
            .clone()
            .oneshot(
                Request::get("/api/workspace")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        let info: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(info["warnings"][0]["kind"], "broken_draft");
        let source = info["warnings"][0]["source"].clone();
        assert_eq!(source["path"], "untitled");
        assert_eq!(source["draft_id"], draft["primary"]["draft_id"]);
        let discard = serde_json::json!({"source": source}).to_string();
        let (status, _) =
            post_window_mutation(&router, "/api/drafts/discard", Some(&discard)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!workspace.drafts_dir().join("untitled").exists());
        assert_eq!(
            std::fs::read_dir(&workspace.paths().drafts_trash)
                .unwrap()
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn create_draft_route_without_body_seeds_the_markdown_draft() {
        // The plain Cmd+N path sends no body and no content-type; it keeps
        // seeding the markdown draft.
        let app = route_test_app();
        let router = crate::router(app.state.clone());

        let (status, body) = post_create_draft(&router, None).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["name"], "untitled");
        let id = body["primary"]["draft_id"].as_str().unwrap();
        assert_eq!(
            app.state
                .workspace
                .test_workspace()
                .expect("markdown draft test workspace")
                .draft_files()
                .unwrap()
                .read_text_with_stat("untitled/draft.md", id)
                .unwrap()
                .0,
            NEW_DRAFT_CONTENT
        );
    }

    #[tokio::test]
    async fn create_draft_route_refuses_an_unknown_kind() {
        let app = route_test_app();
        let router = crate::router(app.state.clone());

        let (status, body) = post_create_draft(&router, Some(r#"{"kind":"sculpture"}"#)).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .contains("sculpture"),
            "unexpected error body: {body}"
        );
        // Nothing was created for the refused request.
        assert!(!app
            .state
            .workspace
            .test_workspace()
            .expect("draft test workspace")
            .drafts_dir()
            .join("untitled")
            .exists());
    }

    // ---- Promotions under the path gate --------------------------------
    //
    // A promotion goes through the real router, on a lane of its own, with
    // a `notes` folder to promote into. A test that holds a promotion does
    // so in a hook that tells the test it is there and waits for its
    // release, bounded; the test looks meanwhile.

    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use chan_workspace::promotion_hooks::{self, Step as At};
    use serde_json::{json, Value};

    use crate::bulk_transfer::test_support::lane_counts;
    use crate::path_gate::ADMISSION_WAIT;
    use crate::self_writes::SelfWriteOrigin;

    /// Bounds a hook's wait for its release.
    const HOLD: Duration = Duration::from_secs(30);

    /// The requested path of a folder promotion, whose stem is `notes/saved`.
    const SAVED: &str = "notes/saved.md";

    /// A served workspace with a `notes` folder, whose transfer lane is its
    /// own. Its self-write notes outlive a slow run, so a test reads a note
    /// or its absence, never its expiry.
    struct Promo {
        _cfg: TempDir,
        _root: TempDir,
        state: Arc<AppState>,
        workspace: Arc<chan_workspace::Workspace>,
        lane: Option<Arc<crate::bulk_transfer::BulkTransferLane>>,
        tenant: crate::bulk_transfer::BulkTransferTenant,
    }

    impl Promo {
        fn new() -> Self {
            let (lane, tenant) = crate::bulk_transfer::test_support::isolated_tenant();
            let cfg = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
            lib.register_workspace(root.path()).unwrap();
            let workspace = lib.open_workspace(root.path()).unwrap();
            workspace.create_dir("notes").unwrap();
            let state = Arc::new(AppState {
                token: Some("secret".to_string()),
                bulk_transfer: tenant.clone(),
                self_writes: Arc::new(crate::self_writes::SelfWrites::with_window(
                    Duration::from_secs(600),
                )),
                ..workspace_app_state(lib, root.path().to_path_buf(), Arc::clone(&workspace))
            });
            Self {
                _cfg: cfg,
                _root: root,
                state,
                workspace,
                lane: Some(lane),
                tenant,
            }
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.workspace.root().join(rel)
        }

        /// The draft `name` with `draft.md`, and `image.png` beside it when
        /// `companion`: its tagged primary.
        fn draft_named(&self, name: &str, companion: bool) -> Value {
            let id = self
                .workspace
                .create_draft(name, "draft.md", "# draft\n")
                .unwrap();
            if companion {
                self.workspace
                    .draft_files()
                    .unwrap()
                    .create_bytes(&format!("{name}/image.png"), &id, &[1, 2, 3])
                    .unwrap();
            }
            json!({"root": "draft", "path": format!("{name}/draft.md"), "draft_id": id})
        }

        /// [`Self::draft_named`] for the draft `untitled`.
        fn draft(&self, companion: bool) -> Value {
            self.draft_named("untitled", companion)
        }

        /// The folder of the draft `untitled`, which promotion hooks are
        /// keyed by.
        fn draft_dir(&self) -> PathBuf {
            self.workspace.drafts_dir().join("untitled")
        }

        /// Whether the draft of `source` takes a pin now.
        fn pinnable(&self, source: &Value) -> bool {
            let id = source["draft_id"].as_str().unwrap();
            self.workspace.pin_draft("untitled", id).is_ok()
        }

        /// Whether the draft of `source` answers a pin `draft_busy` now.
        fn busy(&self, source: &Value) -> bool {
            let id = source["draft_id"].as_str().unwrap();
            matches!(
                self.workspace.pin_draft("untitled", id),
                Err(chan_workspace::ChanError::BusyDraft { .. })
            )
        }

        /// The keys in use, and whether no fence is raised.
        fn clean(&self) -> (usize, bool) {
            (
                self.state.workspace.gate.test_keys_in_use(),
                self.state.workspace.gate.fences().is_empty(),
            )
        }

        fn origin(&self, rel: &str) -> SelfWriteOrigin {
            self.state.self_writes.origin(rel)
        }

        /// What a promotion a test runs by the route's own calls keeps of
        /// the request it does not have: no window, and records under a
        /// nonce of its own, in the generation the gate is in.
        fn asker(&self) -> super::Asker {
            super::Asker {
                window: None,
                records: super::Records {
                    gate: Arc::clone(&self.state.workspace.gate),
                    nonce: Nonce::draw(),
                    generation: self.state.workspace.gate.test_generation(),
                },
            }
        }

        /// The records of the fixture's one promotion, of the draft
        /// `untitled` of `source`, in order, each told in a word: a look at
        /// the draft's source by what it found, `stands` or `changed`, and
        /// the retirement by its outcome. Every record is under one nonce,
        /// in the generation the gate is in, and names that draft by that
        /// lifetime.
        fn recorded(&self, source: &Value) -> Vec<&'static str> {
            let records = self.state.workspace.gate.test_witness().effects();
            let generation = self.state.workspace.gate.test_generation();
            let lifetime = source["draft_id"].as_str().unwrap();
            records
                .iter()
                .map(|record| {
                    assert!(
                        record.nonce == records[0].nonce && record.generation == generation,
                        "a record of another request or generation: {records:?}"
                    );
                    match &record.effect {
                        Effect::SourceCheck { draft, id, stands }
                            if draft == "untitled" && id == lifetime =>
                        {
                            if *stands {
                                "stands"
                            } else {
                                "changed"
                            }
                        }
                        Effect::Retirement { draft, id, outcome }
                            if draft == "untitled" && id == lifetime =>
                        {
                            match outcome {
                                RetirementOutcome::Retired => "retired",
                                RetirementOutcome::KeptChanged => "kept changed",
                                RetirementOutcome::StaleDraft => "stale draft",
                                RetirementOutcome::DraftBroken => "draft broken",
                                RetirementOutcome::Failed => "failed",
                            }
                        }
                        other => panic!("a record that is not of the promotion's draft: {other:?}"),
                    }
                })
                .collect()
        }

        /// Promote `source` to `target`, for the window `w` where one is
        /// given, as a request of its own.
        fn promote(
            &self,
            source: &Value,
            target: &str,
            w: Option<&str>,
        ) -> tokio::task::JoinHandle<Response> {
            let uri = match w {
                Some(w) => format!("/api/drafts/promote?w={w}"),
                None => "/api/drafts/promote".to_owned(),
            };
            let body = json!({"source": source, "target": target}).to_string();
            let request = Request::post(uri)
                .header(header::AUTHORIZATION, "Bearer secret")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap();
            let app = crate::router(Arc::clone(&self.state));
            tokio::spawn(async move { app.oneshot(request).await.unwrap() })
        }
    }

    /// Wait for `ready` by yielding, bounded by the real clock: a paused
    /// clock moves while a lane's thread works, so a look that sleeps would
    /// let it move.
    async fn until_yielding(what: &str, mut ready: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !ready() {
            assert!(start.elapsed() < Duration::from_secs(10), "{what}");
            tokio::task::yield_now().await;
        }
    }

    /// The status, the `Retry-After` and the JSON body of `response`.
    async fn parts(response: Response) -> (StatusCode, Option<String>, Value) {
        let retry = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            retry,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// A promotion's answer, waited for by yielding.
    async fn answered(
        promoting: tokio::task::JoinHandle<Response>,
    ) -> (StatusCode, Option<String>, Value) {
        until_yielding("the promotion is answered", || promoting.is_finished()).await;
        parts(promoting.await.unwrap()).await
    }

    /// A promotion's answer on a paused clock its promotion waits on, the
    /// clock moving while it waits, bounded by `bound` of it.
    async fn answered_within(
        bound: Duration,
        promoting: tokio::task::JoinHandle<Response>,
    ) -> (StatusCode, Option<String>, Value) {
        let response = tokio::time::timeout(bound, promoting)
            .await
            .expect("the promotion is answered in time")
            .unwrap();
        parts(response).await
    }

    /// A promotion held where a hook runs, and the test's end of it.
    struct Held {
        reached: std::sync::mpsc::Receiver<()>,
        release: std::sync::mpsc::Sender<()>,
    }

    /// A hook that says it is there and waits for its release.
    fn holding() -> (impl FnOnce() + Send + 'static, Held) {
        let (reached_tx, reached) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let hook = move || {
            let _ = reached_tx.send(());
            let _ = wait.recv_timeout(HOLD);
        };
        (hook, Held { reached, release })
    }

    impl Held {
        async fn reached(&self) {
            until_yielding("the promotion reaches its hold", || {
                self.reached.try_recv().is_ok()
            })
            .await;
        }

        fn release(self) {
            drop(self.release);
        }
    }

    /// The hidden entries of the folder `dir`: what a promotion stages
    /// beside its target.
    fn stage_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with('.'))
            .collect();
        names.sort();
        names
    }

    /// The names in the folder `dir`, sorted.
    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
            .collect();
        names.sort();
        names
    }

    /// Whether a `promoted` draft frame is waiting on `events`.
    fn promoted_sent(events: &mut tokio::sync::broadcast::Receiver<String>) -> bool {
        use tokio::sync::broadcast::error::TryRecvError;
        loop {
            match events.try_recv() {
                Ok(frame) => {
                    let frame: Value = serde_json::from_str(&frame).unwrap_or(Value::Null);
                    if frame["type"] == "draft" && frame["event"] == "promoted" {
                        return true;
                    }
                }
                Err(TryRecvError::Lagged(_)) => {}
                Err(_) => return false,
            }
        }
    }

    /// Whether a read of `path` is admitted now, tried by the test in an
    /// operation of its own.
    #[cfg(unix)]
    async fn reads(fx: &Promo, path: &str) -> bool {
        let (gate, path) = (Arc::clone(&fx.state.workspace.gate), path.to_owned());
        crate::path_gate::top_level(async move {
            gate.try_admit(crate::path_gate::Op::Read, gate.test_generation(), &path)
                .is_some()
        })
        .await
    }

    /// A route's answer to `uri` with `body`: whether it succeeded, and its
    /// code.
    async fn tried(router: &axum::Router, uri: &str, body: Value) -> (bool, Option<String>) {
        let (status, answer) = post_window_mutation(router, uri, Some(&body.to_string())).await;
        (
            status.is_success(),
            answer["code"].as_str().map(str::to_owned),
        )
    }

    /// A create of the file `path` through the route.
    async fn create(router: &axum::Router, path: &str) -> (bool, Option<String>) {
        tried(
            router,
            "/api/fs",
            json!({"path": path, "is_dir": false, "content": "x\n"}),
        )
        .await
    }

    /// Shut `fx`'s lane down on a thread of its own, as a stopping process
    /// does, and wait by yielding until the lane announces it, by when the
    /// jobs it ends are ended.
    async fn shut_down(fx: &mut Promo) -> std::thread::JoinHandle<()> {
        let changes = crate::bulk_transfer::test_support::lane_changes(&fx.tenant);
        let lane = fx.lane.take().expect("the fixture owns its lane");
        let dropping = std::thread::spawn(move || drop(lane));
        until_yielding("the lane announces its shutdown", || {
            changes.has_changed().unwrap_or(true)
        })
        .await;
        dropping
    }

    /// A one-file promotion stages and publishes under a shared admission
    /// of its target and of the folder that holds it, and notes its target
    /// for the requesting window before it publishes: at its stage the tree
    /// is held shared and each of the two keys has the promotion alone, and
    /// at its publication the target is noted. Once answered no key and no
    /// fence is left.
    #[tokio::test]
    async fn a_one_file_promotion_is_admitted_shared_and_notes_its_window() {
        let fx = Promo::new();
        let source = fx.draft(false);
        let (hook, held) = holding();
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Staged, hook);
        let at_publication = Arc::new(Mutex::new(None));
        let _published = promotion_hooks::at(&fx.draft_dir(), At::Published, {
            let (state, noted) = (Arc::clone(&fx.state), Arc::clone(&at_publication));
            move || *noted.lock().unwrap() = Some(state.self_writes.origin(SAVED))
        });
        let promoting = fx.promote(&source, SAVED, Some("w-1"));
        held.reached().await;
        let gate = &fx.state.workspace.gate;
        let at_stage = (
            gate.test_users(SAVED),
            gate.test_users("notes"),
            gate.test_tree_free(),
        );
        held.release();
        let (status, _, body) = answered(promoting).await;
        let at_publication = at_publication.lock().unwrap().clone();
        assert_eq!(
            (
                at_stage,
                at_publication,
                status,
                body["mode"].clone(),
                fx.origin(SAVED),
                fx.clean()
            ),
            (
                (1, 1, false),
                Some(SelfWriteOrigin::Window("w-1".into())),
                StatusCode::OK,
                json!("file"),
                SelfWriteOrigin::Window("w-1".into()),
                (0, true)
            ),
            "((the target's key users, the folder's, the tree free) at the stage, the target's \
             origin at its publication, the status, the mode, the target's origin, (the keys in \
             use, no fence))"
        );
    }

    /// A new folder stages with its fences alone held: the tree is free and
    /// no key is in use, while the stem and the requested name are fenced.
    /// Meanwhile a move and a create in the folder that holds the target
    /// succeed, a create under the stem and one at the requested name are
    /// each `path_busy`, and the draft's pin is `draft_busy`. It publishes,
    /// leaving no stage.
    #[tokio::test(start_paused = true)]
    async fn a_new_folder_promotion_stages_under_its_fences_alone() {
        let fx = Promo::new();
        fx.workspace.write_text("notes/a.md", "a\n").unwrap();
        let source = fx.draft(true);
        let (hook, held) = holding();
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Staged, hook);
        let promoting = fx.promote(&source, SAVED, None);
        held.reached().await;
        let gate = &fx.state.workspace.gate;
        let at_stage = (
            gate.test_tree_free(),
            gate.test_keys_in_use(),
            gate.fences().covers("notes/saved/x"),
            gate.fences().covers(SAVED),
        );
        let router = crate::router(Arc::clone(&fx.state));
        let others = [
            tried(
                &router,
                "/api/move",
                json!({"from": "notes/a.md", "to": "notes/b.md"}),
            )
            .await,
            create(&router, "notes/c.md").await,
            create(&router, "notes/saved/x.md").await,
            create(&router, SAVED).await,
        ];
        let busy = fx.busy(&source);
        held.release();
        let (status, _, body) = answered(promoting).await;
        let busy_path = (false, Some("path_busy".to_owned()));
        assert_eq!(
            (
                at_stage,
                others,
                busy,
                status,
                body["mode"].clone(),
                stage_entries(&fx.path("notes"))
            ),
            (
                (true, 0, true, true),
                [(true, None), (true, None), busy_path.clone(), busy_path],
                true,
                StatusCode::OK,
                json!("directory_created"),
                Vec::<String>::new()
            ),
            "((the tree free, the keys in use, the stem fenced, the requested name fenced) at the \
             stage, (the move, the create beside, the create under the stem, the create at the \
             requested name), the pin busy, the status, the mode, the stages left)"
        );
    }

    /// A merge claims each entry it places in the stem and the requested
    /// name, not the stem itself, which its admission holds by its key: at
    /// its look the stem's key has the promotion alone, and at its stage a
    /// create beside the entries in the stem succeeds and one at the
    /// requested name is `path_busy`. It merges, leaving the stem's own file
    /// as it was.
    #[tokio::test(start_paused = true)]
    async fn a_merge_claims_its_entries_and_keys_its_stem() {
        use super::promotion_step::{set, Step};
        let fx = Promo::new();
        fx.workspace.create_dir("notes/saved").unwrap();
        fx.workspace
            .write_text("notes/saved/keep.md", "keep\n")
            .unwrap();
        let source = fx.draft(true);
        let stem_users = Arc::new(Mutex::new(None));
        let _names = set(fx.workspace.root(), SAVED, Step::Names, {
            let (gate, users) = (
                Arc::clone(&fx.state.workspace.gate),
                Arc::clone(&stem_users),
            );
            move || *users.lock().unwrap() = Some(gate.test_users("notes/saved"))
        });
        let (hook, held) = holding();
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Staged, hook);
        let promoting = fx.promote(&source, SAVED, None);
        held.reached().await;
        let fences = fx.state.workspace.gate.fences();
        let at_stage = (
            fences.covers("notes/saved/draft.md"),
            fences.covers("notes/saved/image.png"),
            fences.covers("notes/saved/keep.md"),
            fences.covers(SAVED),
        );
        let router = crate::router(Arc::clone(&fx.state));
        let others = [
            create(&router, "notes/saved/other.md").await,
            create(&router, SAVED).await,
        ];
        held.release();
        let (status, _, body) = answered(promoting).await;
        let stem_users = *stem_users.lock().unwrap();
        assert_eq!(
            (
                stem_users,
                at_stage,
                others,
                status,
                body["mode"].clone(),
                fx.workspace.read_text("notes/saved/keep.md").ok()
            ),
            (
                Some(1),
                (true, true, false, true),
                [(true, None), (false, Some("path_busy".to_owned()))],
                StatusCode::OK,
                json!("directory_merged"),
                Some("keep\n".to_owned())
            ),
            "(the stem's key users at the look, (each entry fenced, the stem's file fenced, the \
             requested name fenced) at the stage, (the create in the stem, the create at the \
             requested name), the status, the mode, the stem's file)"
        );
    }

    /// A folder promotion publishes with the tree exclusive and settles
    /// with it shared: at its publication no read is admitted, at its
    /// settle one is. Where the filesystem has no native rename, the
    /// refusal turns the lease shared and the fallback publishes with a
    /// read admitted and the stem still fenced.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_native_refusal_downgrades_then_publishes_by_fallback() {
        let mut seen = Vec::new();
        for no_native in [false, true] {
            let fx = Promo::new();
            let source = fx.draft(true);
            let _forced = no_native.then(|| promotion_hooks::force_no_native(&fx.workspace));
            let (published_hook, published) = holding();
            let (settled_hook, settled) = holding();
            let _published = promotion_hooks::at(&fx.draft_dir(), At::Published, published_hook);
            let _settled = promotion_hooks::at(&fx.draft_dir(), At::Settled, settled_hook);
            let promoting = fx.promote(&source, SAVED, None);
            published.reached().await;
            let at_published = (
                reads(&fx, "other.md").await,
                fx.state.workspace.gate.fences().covers("notes/saved"),
            );
            published.release();
            settled.reached().await;
            let at_settled = reads(&fx, "other.md").await;
            settled.release();
            let (status, _, _) = answered(promoting).await;
            seen.push((no_native, at_published, at_settled, status));
        }
        assert_eq!(
            seen,
            vec![
                (false, (false, true), true, StatusCode::OK),
                (true, (true, true), true, StatusCode::OK),
            ],
            "(no native rename, (a read admitted, the stem fenced) at the publication, a read \
             admitted at the settle, the status)"
        );
    }

    /// A folder promotion whose sealed key is held past its first exclusive
    /// re-entry lands at a later one with its stage kept: one stage before
    /// the first re-entry and the same one after it answered busy, and the
    /// answer once the key is let go, within the second re-entry's wait. Its
    /// source is looked at before each of the two re-entries, the one that
    /// answered busy included, and then the draft is retired.
    #[tokio::test(start_paused = true)]
    async fn a_publication_lands_on_a_later_reentry_without_a_recopy() {
        let fx = Promo::new();
        let source = fx.draft(true);
        let (hook, held) = holding();
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Compared, hook);
        let promoting = fx.promote(&source, SAVED, None);
        held.reached().await;
        let key = fx.state.workspace.gate.test_hold_key("notes").await;
        let before = stage_entries(&fx.path("notes"));
        let attempts = fx.state.workspace.gate.test_attempts();
        held.release();
        until_yielding("the promotion's first re-entry", || {
            fx.state.workspace.gate.test_attempts() > attempts
        })
        .await;
        let first = tokio::time::Instant::now();
        tokio::time::sleep(ADMISSION_WAIT * 3 / 2).await;
        let after = stage_entries(&fx.path("notes"));
        drop(key);
        let (status, _, _) = answered_within(ADMISSION_WAIT * 2, promoting).await;
        let waited = first.elapsed();
        assert_eq!(
            (
                before.len(),
                before == after,
                status,
                (ADMISSION_WAIT..ADMISSION_WAIT * 2).contains(&waited),
                fx.recorded(&source)
            ),
            (
                1,
                true,
                StatusCode::OK,
                true,
                vec!["stands", "stands", "retired"]
            ),
            "(the stages before the first re-entry, the same stage after its busy answer, the \
             status, answered within the second re-entry's wait: {waited:?}, the records)"
        );
    }

    /// A folder promotion whose sealed key is held past three exclusive
    /// re-entries answers `path_busy` with `Retry-After: 1` three waits
    /// from its first, its stage removed, its draft pinnable, no fence, no
    /// note, and its slot freed once answered.
    #[tokio::test(start_paused = true)]
    async fn three_busy_reentries_remove_the_stage_and_answer_path_busy() {
        let fx = Promo::new();
        let source = fx.draft(true);
        let (hook, held) = holding();
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Compared, hook);
        let promoting = fx.promote(&source, SAVED, Some("w-6"));
        held.reached().await;
        let key = fx.state.workspace.gate.test_hold_key("notes").await;
        let attempts = fx.state.workspace.gate.test_attempts();
        held.release();
        until_yielding("the promotion's first re-entry", || {
            fx.state.workspace.gate.test_attempts() > attempts
        })
        .await;
        let first = tokio::time::Instant::now();
        let (status, retry, body) = answered_within(ADMISSION_WAIT * 5, promoting).await;
        let waited = first.elapsed();
        until_yielding("the promotion's slot freed", || {
            lane_counts(&fx.tenant) == (0, 0)
        })
        .await;
        let left = (
            stage_entries(&fx.path("notes")),
            fx.pinnable(&source),
            fx.state.workspace.gate.fences().is_empty(),
            fx.origin("notes/saved"),
        );
        drop(key);
        assert_eq!(
            (status, retry, body["code"].clone(), waited, left),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("1".to_owned()),
                json!("path_busy"),
                ADMISSION_WAIT * 3,
                (Vec::new(), true, true, SelfWriteOrigin::Unnoted)
            ),
            "(the status, the Retry-After, the code, the wait from the first re-entry, (the stages \
             left, the draft pinnable, no fence, the stem's origin))"
        );
    }

    /// A draft written on disk while it is staged is `path_changed` naming
    /// the target, for a draft of one file and for a new folder: nothing at
    /// the target, the draft pinnable, nothing noted.
    #[tokio::test]
    async fn a_draft_written_while_staged_is_path_changed() {
        let mut seen = Vec::new();
        for companion in [false, true] {
            let fx = Promo::new();
            let source = fx.draft(companion);
            let primary = fx.draft_dir().join("draft.md");
            let _at = promotion_hooks::at(&fx.draft_dir(), At::Staged, move || {
                std::fs::write(primary, "# written while staged\n").unwrap()
            });
            let (status, _, body) = answered(fx.promote(&source, SAVED, Some("w-7"))).await;
            let target = if companion { "notes/saved" } else { SAVED };
            seen.push((
                companion,
                status,
                body["code"].clone(),
                body["paths"].clone(),
                fx.path(target).exists(),
                fx.pinnable(&source),
                fx.origin(target),
            ));
        }
        assert_eq!(
            seen,
            [(false, SAVED), (true, "notes/saved")]
                .map(|(companion, target)| (
                    companion,
                    StatusCode::CONFLICT,
                    json!("path_changed"),
                    json!([target]),
                    false,
                    true,
                    SelfWriteOrigin::Unnoted
                ))
                .to_vec(),
            "(companions, the status, the code, the paths, the target made, the draft pinnable, \
             the target's origin)"
        );
    }

    /// A folder publication refused, the folder that holds its target
    /// replaced since its stage, is `path_changed`: its exclusive lease is
    /// let go before its stage is removed and its fences after it, no stage
    /// is left in either folder, the draft is pinnable and the stem's note
    /// is cancelled.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_folder_publication_lets_the_tree_go_before_its_stage() {
        use super::promotion_step::{set, Step};
        let fx = Promo::new();
        let source = fx.draft(true);
        let (notes, moved) = (fx.path("notes"), fx.path("notes-old"));
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Compared, {
            let (notes, moved) = (notes.clone(), moved.clone());
            move || {
                std::fs::rename(&notes, &moved).unwrap();
                std::fs::create_dir(&notes).unwrap();
            }
        });
        let tree_free = Arc::new(Mutex::new(Vec::new()));
        let _discard = set(fx.workspace.root(), SAVED, Step::Discard, {
            let (gate, tree_free) = (Arc::clone(&fx.state.workspace.gate), Arc::clone(&tree_free));
            move || {
                let fenced = gate.fences().covers("notes/saved");
                tree_free
                    .lock()
                    .unwrap()
                    .push((gate.test_tree_free(), fenced));
            }
        });
        let (status, _, body) = answered(fx.promote(&source, SAVED, Some("w-8"))).await;
        let recorded = tree_free.lock().unwrap().clone();
        assert_eq!(
            (
                status,
                body["code"].clone(),
                recorded,
                stage_entries(&notes),
                stage_entries(&moved),
                fx.pinnable(&source),
                fx.origin("notes/saved")
            ),
            (
                StatusCode::CONFLICT,
                json!("path_changed"),
                vec![(true, true)],
                Vec::new(),
                Vec::new(),
                true,
                SelfWriteOrigin::Unnoted
            ),
            "(the status, the code, (the tree free, the stem fenced) at each stage's removal, the \
             stages left in the folder and in the one moved away, the draft pinnable, the stem's \
             origin)"
        );
    }

    /// On Windows the folder that holds the target cannot be replaced once
    /// the draft is staged: the stage holds handles on it and inside it, and
    /// NTFS refuses to rename a folder while a handle inside it is open. The
    /// rename is refused, and the publication then lands whole: no stage is
    /// let go unpublished and none is left, nothing is where the rename
    /// asked, the stem is noted for the window and the draft is retired.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_refused_folder_publication_lets_the_tree_go_before_its_stage() {
        use super::promotion_step::{set, Step};
        let fx = Promo::new();
        let source = fx.draft(true);
        let (notes, moved) = (fx.path("notes"), fx.path("notes-old"));
        let (hook, renamed) = renaming(notes.clone(), moved.clone());
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Compared, hook);
        let discarded = Arc::new(Mutex::new(0));
        let _discard = set(fx.workspace.root(), SAVED, Step::Discard, {
            let discarded = Arc::clone(&discarded);
            move || *discarded.lock().unwrap() += 1
        });
        let (status, _, body) = answered(fx.promote(&source, SAVED, Some("w-8"))).await;
        assert!(
            refused_while_open(&renamed),
            "the rename once staged: {renamed:?}"
        );
        let discarded = *discarded.lock().unwrap();
        assert_eq!(
            (
                status,
                body["mode"].clone(),
                discarded,
                entries(&fx.path("notes/saved")),
                stage_entries(&notes),
                moved.exists(),
                fx.draft_dir().exists(),
                fx.origin("notes/saved")
            ),
            (
                StatusCode::OK,
                json!("directory_created"),
                0,
                vec!["draft.md".to_owned(), "image.png".to_owned()],
                Vec::<String>::new(),
                false,
                false,
                SelfWriteOrigin::Window("w-8".into())
            ),
            "(the status, the mode, the stages let go unpublished, what the stem holds, the stages \
             left, a folder where the rename asked, the draft's folder, the stem's origin)"
        );
    }

    /// A one-file publication that meets a file another writer put at its
    /// target is refused as a taken name: the writer's file as written, no
    /// stage left, the draft pinnable, the target's note cancelled.
    #[tokio::test]
    async fn a_refused_file_publication_keeps_the_name_it_met_and_its_draft() {
        let fx = Promo::new();
        let source = fx.draft(false);
        let target = fx.path(SAVED);
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Compared, {
            let target = target.clone();
            move || std::fs::write(target, "theirs\n").unwrap()
        });
        let (status, _, body) = answered(fx.promote(&source, SAVED, Some("w-8"))).await;
        assert_eq!(
            (
                status,
                body["code"].clone(),
                std::fs::read_to_string(&target).ok(),
                stage_entries(&fx.path("notes")),
                fx.pinnable(&source),
                fx.origin(SAVED)
            ),
            (
                StatusCode::CONFLICT,
                Value::Null,
                Some("theirs\n".to_owned()),
                Vec::new(),
                true,
                SelfWriteOrigin::Unnoted
            ),
            "(the status, the code, the target, the stages left, the draft pinnable, the target's \
             origin)"
        );
    }

    /// A draft pinned when a promotion first tries its lifecycle is tried
    /// again on the pace, with nothing held between tries, and promoted once
    /// the pin drops, within one admission's wait.
    #[tokio::test(start_paused = true)]
    async fn a_pinned_draft_is_tried_again_then_promoted() {
        let fx = Promo::new();
        let source = fx.draft(false);
        let pin = fx
            .workspace
            .pin_draft("untitled", source["draft_id"].as_str().unwrap())
            .unwrap();
        let attempts = fx.state.workspace.gate.test_attempts();
        let promoting = fx.promote(&source, "saved.md", None);
        until_yielding("the promotion's first try", || {
            fx.state.workspace.gate.test_attempts() > attempts
        })
        .await;
        let first = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(pin);
        let (status, _, _) = answered_within(ADMISSION_WAIT * 2, promoting).await;
        let (waited, tries) = (
            first.elapsed(),
            fx.state.workspace.gate.test_attempts() - attempts,
        );
        assert_eq!(
            (status, tries >= 2, waited < ADMISSION_WAIT),
            (StatusCode::OK, true, true),
            "(the status, tried again: {tries}, within an admission's wait: {waited:?})"
        );
    }

    /// One deadline covers a promotion's admission and its lifecycle: a pin
    /// held past it is `draft_busy` at the deadline, holding nothing; a key
    /// held past it is `path_busy`; and a key taken between two tries of a
    /// pinned draft is `path_busy` too, its re-admission waiting at it.
    #[tokio::test(start_paused = true)]
    async fn a_draft_pinned_past_the_deadline_is_draft_busy_and_a_held_key_path_busy() {
        let pinned = {
            let fx = Promo::new();
            let source = fx.draft(false);
            let id = source["draft_id"].as_str().unwrap();
            let pin = fx.workspace.pin_draft("untitled", id).unwrap();
            let attempts = fx.state.workspace.gate.test_attempts();
            let promoting = fx.promote(&source, SAVED, None);
            until_yielding("the promotion's first try", || {
                fx.state.workspace.gate.test_attempts() > attempts
            })
            .await;
            let first = tokio::time::Instant::now();
            let (status, retry, body) = answered_within(ADMISSION_WAIT * 2, promoting).await;
            let answered_at = first.elapsed();
            drop(pin);
            (
                status,
                retry,
                body["code"].clone(),
                body["name"].clone(),
                answered_at,
                fx.clean(),
                fx.recorded(&source),
            )
        };
        let keyed = {
            let fx = Promo::new();
            let source = fx.draft(false);
            let key = fx.state.workspace.gate.test_hold_key("notes").await;
            let promoting = fx.promote(&source, SAVED, None);
            let (status, retry, body) = answered_within(ADMISSION_WAIT * 2, promoting).await;
            drop(key);
            (
                status,
                retry,
                body["code"].clone(),
                fx.pinnable(&source),
                fx.recorded(&source),
            )
        };
        let both = {
            let fx = Promo::new();
            let source = fx.draft(false);
            let id = source["draft_id"].as_str().unwrap();
            let pin = fx.workspace.pin_draft("untitled", id).unwrap();
            let attempts = fx.state.workspace.gate.test_attempts();
            let promoting = fx.promote(&source, SAVED, None);
            until_yielding("the promotion's first try", || {
                fx.state.workspace.gate.test_attempts() > attempts
            })
            .await;
            let key = fx.state.workspace.gate.test_hold_key("notes").await;
            let (status, retry, body) = answered_within(ADMISSION_WAIT * 2, promoting).await;
            drop(key);
            drop(pin);
            (
                status,
                retry,
                body["code"].clone(),
                fx.pinnable(&source),
                fx.recorded(&source),
            )
        };
        let busy = StatusCode::SERVICE_UNAVAILABLE;
        let path_busy = (
            busy,
            Some("1".to_owned()),
            json!("path_busy"),
            true,
            Vec::<&str>::new(),
        );
        assert_eq!(
            (pinned, keyed, both),
            (
                (
                    busy,
                    Some("1".to_owned()),
                    json!("draft_busy"),
                    json!("untitled"),
                    ADMISSION_WAIT,
                    (0, true),
                    Vec::<&str>::new()
                ),
                path_busy.clone(),
                path_busy,
            ),
            "((the pinned draft's status, Retry-After, code, name, answered after, (keys in \
             use, no fence), no record), (the held key's status, Retry-After, code, draft \
             pinnable, no record), (the key taken between tries: the same))"
        );
    }

    #[tokio::test]
    async fn a_promotion_refuses_a_dirty_drawing_at_a_free_name() {
        let fx = Promo::new();
        let path = "saved.md";
        let canvas =
            crate::path_gate::http::files::dirty_drawing_at_free_name(&fx.state, path).await;
        let source = fx.draft(false);
        let (status, _, body) = answered(fx.promote(&source, path, None)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(
            canvas.session().http_write_view().conflict_mtime_ns,
            Some(None)
        );
        assert!(fx.pinnable(&source));
        assert!(!fx.path(path).exists());
        assert!(!fx.state.self_writes.should_suppress(path));
        assert_eq!(fx.clean(), (0, true));
    }

    /// A drawing freeze refuses a promotion
    /// before its preparation: the live document session at its target,
    /// whose file is gone, is not removed and its history stays stored.
    #[tokio::test]
    async fn a_drawing_freeze_refuses_a_promotion_before_its_preparation() {
        let fx = Promo::new();
        let path = "saved.md";
        fx.workspace.write_text(path, "same").unwrap();
        let stat = fx.workspace.stat(path).unwrap();
        crate::path_gate::doc_sessions::seed_cold_checkpoint(
            &fx.workspace,
            path,
            b"same",
            stat.mtime_ns,
            7,
        );
        let stored = || {
            crate::path_gate::doc_sessions::cold_authority(&fx.workspace, path, "same", &stat)
                .is_some()
        };
        let page = fx
            .state
            .workspace
            .docs
            .attach(&fx.workspace, path, "w", None)
            .await
            .unwrap();
        std::fs::remove_file(fx.path(path)).unwrap();
        let source = fx.draft(false);
        let frozen = fx.state.workspace.scenes.freeze();
        let (status, retry, _) = answered(fx.promote(&source, path, None)).await;
        let seen = (
            status,
            retry,
            page.session().is_removed(),
            stored(),
            fx.pinnable(&source),
            fx.path(path).exists(),
        );
        drop(frozen);
        assert_eq!(
            seen,
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("1".to_owned()),
                false,
                true,
                true,
                false
            ),
            "(the status, the Retry-After, the session removed, the history stored, the draft \
             pinnable, the target made)"
        );
    }

    /// A close of the editors that begins in a promotion's preparation, at
    /// the unlink of the history it retires, answers frozen and publishes
    /// nothing, even where the close has ended by the publication's job.
    #[tokio::test]
    async fn a_freeze_met_in_preparation_publishes_nothing() {
        use super::promotion_step::{set, Step};
        use chan_workspace::sidecar_store::stages::{self, Stage};
        let fx = Promo::new();
        let path = "saved.md";
        fx.workspace.write_text(path, "same").unwrap();
        let stat = fx.workspace.stat(path).unwrap();
        crate::path_gate::doc_sessions::seed_cold_checkpoint(
            &fx.workspace,
            path,
            b"same",
            stat.mtime_ns,
            7,
        );
        let _page = fx
            .state
            .workspace
            .docs
            .attach(&fx.workspace, path, "w", None)
            .await
            .unwrap();
        std::fs::remove_file(fx.path(path)).unwrap();
        let source = fx.draft(false);
        let store = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
        let closes = Arc::new(Mutex::new(Vec::new()));
        let _observing = stages::observe({
            let (docs, closes) = (Arc::clone(&fx.state.workspace.docs), Arc::clone(&closes));
            move |at, named, reached| {
                if at == store.as_path()
                    && named == "lineage/f/saved.md/record"
                    && reached == Stage::Unlink
                {
                    closes.lock().unwrap().push(docs.freeze());
                }
                Ok(())
            }
        });
        let _issue = set(fx.workspace.root(), path, Step::Issue, {
            let closes = Arc::clone(&closes);
            move || closes.lock().unwrap().clear()
        });
        let (status, retry, _) = answered(fx.promote(&source, path, Some("w-12"))).await;
        let held = std::mem::take(&mut *closes.lock().unwrap()).len();
        assert_eq!(
            (status, retry, fx.path(path).exists(), fx.origin(path), held),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("1".to_owned()),
                false,
                SelfWriteOrigin::Unnoted,
                1
            ),
            "(the status, the Retry-After, the target made, its origin, the closes begun at the \
             unlink still held)"
        );
    }

    /// A close of the editors that begins before a promotion's publication
    /// job looks at it publishes nothing: for a draft of one file, for a new
    /// folder, and, where the native rename is missing, for one whose close
    /// begins once its lease turned shared. Each answers frozen, removes
    /// its stage and leaves its draft pinnable.
    #[tokio::test]
    async fn a_freeze_begun_before_the_issue_job_publishes_nothing() {
        use super::promotion_step::{set, Step};
        let legs: Vec<(bool, Step)> = [(false, Step::Issue), (true, Step::Issue)]
            .into_iter()
            .chain(cfg!(unix).then_some((true, Step::Fallback)))
            .collect();
        let mut seen = Vec::new();
        for (companion, at) in legs.iter().copied() {
            let fx = Promo::new();
            let source = fx.draft(companion);
            #[cfg(unix)]
            let _forced =
                (at == Step::Fallback).then(|| promotion_hooks::force_no_native(&fx.workspace));
            let frozen = Arc::new(Mutex::new(Vec::new()));
            let _step = set(fx.workspace.root(), SAVED, at, {
                let (scenes, frozen) =
                    (Arc::clone(&fx.state.workspace.scenes), Arc::clone(&frozen));
                move || frozen.lock().unwrap().push(scenes.freeze())
            });
            let (status, retry, _) = answered(fx.promote(&source, SAVED, None)).await;
            frozen.lock().unwrap().clear();
            let target = if companion { "notes/saved" } else { SAVED };
            seen.push((
                status,
                retry,
                stage_entries(&fx.path("notes")),
                fx.path(target).exists(),
                fx.pinnable(&source),
            ));
        }
        let frozen = (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("1".to_owned()),
            Vec::<String>::new(),
            false,
            true,
        );
        assert_eq!(
            seen,
            vec![frozen; legs.len()],
            "(the status, the Retry-After, the stages left, the target made, the draft pinnable) \
             for {legs:?}"
        );
    }

    /// A folder promotion's request dropped while its stage is held does
    /// not end it: it publishes, frees its slot and announces itself.
    #[tokio::test]
    async fn a_request_dropped_while_its_stage_is_held_still_promotes() {
        let fx = Promo::new();
        let source = fx.draft(true);
        let mut events = fx.state.events_tx.subscribe();
        let (hook, held) = holding();
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Staged, hook);
        let promoting = fx.promote(&source, SAVED, None);
        held.reached().await;
        promoting.abort();
        until_yielding("the dropped request ends", || promoting.is_finished()).await;
        held.release();
        until_yielding("the promotion's slot freed", || {
            lane_counts(&fx.tenant) == (0, 0)
        })
        .await;
        let announced = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if promoted_sent(&mut events) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok();
        assert_eq!(
            (announced, fx.path("notes/saved/draft.md").exists()),
            (true, true),
            "(announced, published)"
        );
    }

    /// A lane shut down while a folder promotion waits to stage stages
    /// nothing: `promotion did not complete`, the draft pinnable, no fence.
    #[tokio::test]
    async fn a_lane_shut_down_before_its_promotion_stages_stages_nothing() {
        use super::promotion_step::{set, Step};
        let mut fx = Promo::new();
        let source = fx.draft(true);
        let (hook, held) = holding();
        let hook = Mutex::new(Some(hook));
        let _stage = set(fx.workspace.root(), SAVED, Step::Stage, move || {
            let hook = hook.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
        });
        let staged = Arc::new(AtomicBool::new(false));
        let _staged = promotion_hooks::at(&fx.draft_dir(), At::Staged, {
            let staged = Arc::clone(&staged);
            move || staged.store(true, Ordering::SeqCst)
        });
        let promoting = fx.promote(&source, SAVED, None);
        held.reached().await;
        let dropping = shut_down(&mut fx).await;
        held.release();
        let (status, _, body) = answered(promoting).await;
        dropping.join().unwrap();
        assert_eq!(
            (
                status,
                body["error"].clone(),
                staged.load(Ordering::SeqCst),
                fx.pinnable(&source),
                fx.state.workspace.gate.fences().is_empty()
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!("promotion did not complete"),
                false,
                true,
                true
            ),
            "(the status, the error, staged, the draft pinnable, no fence)"
        );
    }

    /// A lane shut down while a folder promotion stages removes its stage:
    /// `promotion did not complete`, no stage left, the draft pinnable, no
    /// fence.
    #[tokio::test]
    async fn a_lane_shut_down_once_its_promotion_staged_removes_the_stage() {
        let mut fx = Promo::new();
        let source = fx.draft(true);
        let (hook, held) = holding();
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Staged, hook);
        let promoting = fx.promote(&source, SAVED, None);
        held.reached().await;
        let dropping = shut_down(&mut fx).await;
        held.release();
        let (status, _, body) = answered(promoting).await;
        dropping.join().unwrap();
        until_yielding("the promotion let go", || {
            stage_entries(&fx.path("notes")).is_empty()
                && fx.state.workspace.gate.fences().is_empty()
        })
        .await;
        assert_eq!(
            (status, body["error"].clone(), fx.pinnable(&source)),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!("promotion did not complete"),
                true
            ),
            "(the status, the error, the draft pinnable)"
        );
    }

    /// A lane shut down while a folder promotion waits at its exclusive
    /// re-entry, a sealed key held, lets the promotion go at once with no
    /// lease: answered within an admission's wait of the shutdown, then no
    /// stage, no fence, no slot, the draft pinnable, and the key still the
    /// test's.
    #[tokio::test(start_paused = true)]
    async fn a_lane_shut_down_during_the_reentry_lets_the_promotion_go() {
        let mut fx = Promo::new();
        let source = fx.draft(true);
        let (hook, held) = holding();
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Compared, hook);
        let promoting = fx.promote(&source, SAVED, None);
        held.reached().await;
        let key = fx.state.workspace.gate.test_hold_key("notes").await;
        let attempts = fx.state.workspace.gate.test_attempts();
        held.release();
        until_yielding("the promotion's first re-entry", || {
            fx.state.workspace.gate.test_attempts() > attempts
        })
        .await;
        let dropping = shut_down(&mut fx).await;
        let shut = tokio::time::Instant::now();
        let (status, _, body) = answered_within(ADMISSION_WAIT * 5, promoting).await;
        let waited = shut.elapsed();
        dropping.join().unwrap();
        until_yielding("the promotion let go", || {
            stage_entries(&fx.path("notes")).is_empty()
                && fx.state.workspace.gate.fences().is_empty()
                && lane_counts(&fx.tenant) == (0, 0)
        })
        .await;
        let held_key = fx.state.workspace.gate.test_users("notes");
        drop(key);
        assert_eq!(
            (
                status,
                body["error"].clone(),
                waited < ADMISSION_WAIT,
                fx.pinnable(&source),
                held_key
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!("promotion did not complete"),
                true,
                true,
                1
            ),
            "(the status, the error, answered within an admission's wait of the shutdown: \
             {waited:?}, the draft pinnable, the held key's users)"
        );
    }

    /// A full lane refuses a folder promotion before anything is asked of
    /// the path gate, with `Retry-After: 1`; a one-file promotion, which
    /// takes no slot, is promoted on the same lane.
    #[tokio::test]
    async fn a_full_lane_refuses_a_folder_promotion_before_its_admission() {
        let fx = Promo::new();
        let source = fx.draft(true);
        let (releases, held) = crate::bulk_transfer::test_support::saturate_admission(&fx.tenant);
        let attempts = fx.state.workspace.gate.test_attempts();
        let (status, retry, _) = answered(fx.promote(&source, SAVED, None)).await;
        let tries = fx.state.workspace.gate.test_attempts() - attempts;
        let single = fx.draft_named("single", false);
        let (single_status, _, _) = answered(fx.promote(&single, "notes/single.md", None)).await;
        drop(releases);
        drop(held);
        assert_eq!(
            (status, retry, tries, single_status),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("1".to_owned()),
                0,
                StatusCode::OK
            ),
            "(the folder promotion's status, its Retry-After, the gate's attempts, the one-file \
             promotion's status)"
        );
    }

    /// A folder a streamed write may still take back refuses a promotion
    /// built on it as `path_busy`, with nothing staged: the folder that
    /// holds the target, for a draft of one file and for a new folder, and
    /// a merge's stem.
    #[tokio::test]
    async fn a_provisional_folder_refuses_the_promotion() {
        let legs = [(false, false), (true, false), (true, true)];
        let mut seen = Vec::new();
        for (companion, merge) in legs {
            let fx = Promo::new();
            if merge {
                fx.workspace.create_dir("notes/saved").unwrap();
            }
            let source = fx.draft(companion);
            let folder = if merge { "notes/saved" } else { "notes" };
            let hold = fx.state.workspace.provisional.hold(&[folder.to_owned()]);
            let (status, retry, body) = answered(fx.promote(&source, SAVED, None)).await;
            drop(hold);
            let placed = if companion {
                "notes/saved/draft.md"
            } else {
                SAVED
            };
            seen.push((
                (companion, merge),
                status,
                retry,
                body["code"].clone(),
                stage_entries(&fx.path("notes")),
                fx.path(placed).exists(),
            ));
        }
        assert_eq!(
            seen,
            legs.map(|leg| (
                leg,
                StatusCode::SERVICE_UNAVAILABLE,
                Some("1".to_owned()),
                json!("path_busy"),
                Vec::new(),
                false
            ))
            .to_vec(),
            "((companions, a merge), the status, the Retry-After, the code, the stages left, the \
             draft placed)"
        );
    }

    /// A draft promoted once is `draft_stale` to a second promotion, and a
    /// draft whose marker is gone before the request is broken, 400.
    #[tokio::test]
    async fn a_promoted_draft_promoted_again_is_stale_and_a_markerless_draft_is_broken() {
        let fx = Promo::new();
        let source = fx.draft(false);
        let (first, _, _) = answered(fx.promote(&source, "saved.md", None)).await;
        let (again, _, body) = answered(fx.promote(&source, "other.md", None)).await;
        let markerless = Promo::new();
        let source = markerless.draft(false);
        std::fs::remove_file(markerless.draft_dir().join(".chan-draft-id")).unwrap();
        let (broken, _, _) = answered(markerless.promote(&source, "saved.md", None)).await;
        assert_eq!(
            (first, again, body["code"].clone(), broken),
            (
                StatusCode::OK,
                StatusCode::CONFLICT,
                json!("draft_stale"),
                StatusCode::BAD_REQUEST
            ),
            "(the first promotion, the second, its code, the markerless draft's promotion)"
        );
    }

    /// The promotion's handler does its file work on the blocking pool:
    /// held, the pool keeps it from answering, and released, the target is
    /// published.
    #[test]
    fn the_promotion_handler_waits_for_the_blocking_pool() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                let fx = Promo::new();
                let source = fx.draft(false);
                let body = json!({"source": source, "target": "saved.md"}).to_string();
                let request = Request::post("/api/drafts/promote")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap();
                let router = crate::router(Arc::clone(&fx.state));
                let response =
                    crate::state::test_support::assert_uses_blocking_pool(router.oneshot(request))
                        .await
                        .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert!(fx.path("saved.md").exists());
            });
    }

    /// A name another program takes after a folder promotion's plan refuses
    /// it under its admission, before anything is staged: the taken name
    /// as written, no stem, the draft pinnable, no key and no fence.
    #[tokio::test]
    async fn a_name_taken_after_the_plan_refuses_a_folder_promotion() {
        let fx = Promo::new();
        let source = fx.draft(true);
        let requested = fx.path(SAVED);
        let _planned = promotion_hooks::at(&fx.draft_dir(), At::Planned, {
            let requested = requested.clone();
            move || std::fs::write(requested, "theirs\n").unwrap()
        });
        let staged = Arc::new(AtomicBool::new(false));
        let _staged = promotion_hooks::at(&fx.draft_dir(), At::Staged, {
            let staged = Arc::clone(&staged);
            move || staged.store(true, Ordering::SeqCst)
        });
        let (status, _, body) = answered(fx.promote(&source, SAVED, None)).await;
        assert_eq!(
            (
                status,
                body["code"].clone(),
                fx.path("notes/saved").exists(),
                std::fs::read_to_string(&requested).ok(),
                fx.pinnable(&source),
                fx.clean(),
                staged.load(Ordering::SeqCst)
            ),
            (
                StatusCode::CONFLICT,
                Value::Null,
                false,
                Some("theirs\n".to_owned()),
                true,
                (0, true),
                false
            ),
            "(the status, the code, the stem made, the taken name, the draft pinnable, (keys in \
             use, no fence), staged)"
        );
    }

    /// A drawing whose first attach, admitted before the promotion's claim,
    /// registers its session under the staged stem refuses the publication
    /// as `path_changed`: no stem, no stage, the draft pinnable, no key, no
    /// fence, no note, and the drawing's session still registered.
    #[tokio::test]
    async fn a_drawing_attached_under_a_staged_folder_refuses_its_publication() {
        use crate::path_gate::doc_sessions::recovery::{
            self, RecoveryAuthority, RecoveryBaseline, RecoveryKind, RecoveryRecord, RecoveryState,
        };
        let fx = Promo::new();
        let drawing = "notes/saved/x.excalidraw";
        let record = RecoveryRecord::new(
            RecoveryKind::Scene,
            drawing.into(),
            RecoveryAuthority {
                content: NEW_DIAGRAM_CONTENT.into(),
                version: 2,
                write_budget: 1024,
                flushed_mtime_ns: None,
            },
            RecoveryBaseline {
                content: NEW_DIAGRAM_CONTENT.into(),
                content_hash: crate::disk_echo::content_hash(NEW_DIAGRAM_CONTENT),
                mtime_ns: None,
                authority_version: 1,
            },
            RecoveryState::Dirty,
        );
        recovery::store(&fx.workspace, &record).unwrap();
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release_attach, released) = tokio::sync::oneshot::channel();
        fx.state
            .workspace
            .scenes
            .test_hold_next_read(crate::path_gate::doc_sessions::RecordGate {
                entered: entered_tx,
                release: released,
            });
        let attach = tokio::spawn(crate::path_gate::top_level({
            let (scenes, workspace) = (
                Arc::clone(&fx.state.workspace.scenes),
                Arc::clone(&fx.workspace),
            );
            async move {
                scenes
                    .attach(&workspace, drawing, "w1")
                    .await
                    .map_err(|error| error.to_string())
            }
        }));
        tokio::time::timeout(HOLD, entered)
            .await
            .expect("fixture: the attach holds its path before its read")
            .unwrap();
        let source = fx.draft(true);
        let (hook, held) = holding();
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Staged, hook);
        let promoting = fx.promote(&source, SAVED, Some("w-22"));
        held.reached().await;
        release_attach.send(()).unwrap();
        let handle = tokio::time::timeout(HOLD, attach)
            .await
            .expect("the attach returns")
            .unwrap();
        held.release();
        let (status, _, body) = answered(promoting).await;
        let registered = fx.state.workspace.scenes.get(drawing).is_some();
        assert_eq!(
            (
                handle.is_ok(),
                status,
                body["code"].clone(),
                fx.path("notes/saved").exists(),
                stage_entries(&fx.path("notes")),
                fx.pinnable(&source),
                fx.clean(),
                fx.origin("notes/saved"),
                registered
            ),
            (
                true,
                StatusCode::CONFLICT,
                json!("path_changed"),
                false,
                Vec::new(),
                true,
                (0, true),
                SelfWriteOrigin::Unnoted,
                true
            ),
            "(attached, the status, the code, the stem made, the stages left, the draft pinnable, \
             (keys in use, no fence), the stem's origin, the drawing's session registered)"
        );
        drop(handle);
    }

    /// A history at a path under the stem with no file there, swept by the
    /// promotion's preparation after its seal, refuses nothing: the folder
    /// is created and the history no longer indexed.
    #[tokio::test]
    async fn a_history_swept_under_the_stem_refuses_nothing() {
        let fx = Promo::new();
        crate::path_gate::doc_sessions::seed_cold_checkpoint(
            &fx.workspace,
            "notes/saved/old.md",
            b"old\n",
            None,
            1,
        );
        fx.state
            .workspace
            .docs
            .ensure_inventory(&fx.workspace)
            .await;
        let indexed = || {
            fx.state
                .workspace
                .docs
                .indexed_paths(&["notes/saved".to_owned()])
                .unwrap()
                .contains(&"notes/saved/old.md".to_owned())
        };
        assert!(indexed(), "fixture: the history is indexed");
        let source = fx.draft(true);
        let (status, _, body) = answered(fx.promote(&source, SAVED, None)).await;
        assert_eq!(
            (status, body["mode"].clone(), indexed()),
            (StatusCode::OK, json!("directory_created"), false),
            "(the status, the mode, the history indexed)"
        );
    }

    /// A claim that a lane shutdown wins under the exclusive lease lets the
    /// lease go before the stage is removed, on a blocking pool of one
    /// thread whose queue runs in order: a step after the lost claim waits
    /// for a job of that pool, so a removal already handed to it runs
    /// first. `promotion did not complete`, the step reached at both of its
    /// places, then no stage, no fence, no slot, and the draft pinnable.
    #[test]
    fn a_claim_lost_under_the_exclusive_lease_lets_the_lease_go_before_the_stage() {
        use super::promotion_step::{set, Step};
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut fx = Promo::new();
            let source = fx.draft(true);
            let root = fx.workspace.root().to_path_buf();
            let lane = Mutex::new(fx.lane.take());
            let _claim = set(&root, SAVED, Step::Claim, move || {
                let lane = lane.lock().unwrap().take();
                drop(lane);
            });
            let pool = tokio::runtime::Handle::current();
            let lost = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let _lost = set(&root, SAVED, Step::ClaimLost, {
                let lost = Arc::clone(&lost);
                move || {
                    lost.fetch_add(1, Ordering::SeqCst);
                    let (ran, done) = std::sync::mpsc::channel();
                    drop(pool.spawn_blocking(move || {
                        let _ = ran.send(());
                    }));
                    let _ = done.recv_timeout(HOLD);
                }
            });
            let tree_free = Arc::new(Mutex::new(Vec::new()));
            let _discard = set(&root, SAVED, Step::Discard, {
                let (gate, tree_free) =
                    (Arc::clone(&fx.state.workspace.gate), Arc::clone(&tree_free));
                move || tree_free.lock().unwrap().push(gate.test_tree_free())
            });
            let (status, _, body) = answered(fx.promote(&source, SAVED, None)).await;
            until_yielding("the promotion let go", || {
                stage_entries(&fx.path("notes")).is_empty()
                    && fx.state.workspace.gate.fences().is_empty()
                    && lane_counts(&fx.tenant) == (0, 0)
            })
            .await;
            let recorded = tree_free.lock().unwrap().clone();
            assert_eq!(
                (
                    status,
                    body["error"].clone(),
                    lost.load(Ordering::SeqCst),
                    recorded,
                    fx.pinnable(&source)
                ),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!("promotion did not complete"),
                    2,
                    vec![true],
                    true
                ),
                "(the status, the error, the lost claim's steps reached, the tree free at each \
                 stage's removal, the draft pinnable)"
            );
        });
    }

    /// A folder promotion of `source` to `notes/saved.md` up to its
    /// publication, by the route's own calls.
    async fn issued_publication(fx: &Promo, source: &Value) -> super::PromotionPublication {
        let payload: super::TaggedDraftPromotePayload =
            serde_json::from_value(json!({"source": source, "target": SAVED})).unwrap();
        let state = Arc::clone(&fx.state);
        let generation = fx.state.workspace.gate.test_generation();
        let promoting = super::promotion(
            state,
            Arc::clone(&fx.workspace),
            payload,
            fx.asker(),
            generation,
        );
        match promoting.await {
            Ok(super::Publication::Folder(publication)) => *publication,
            _ => panic!("fixture: the promotion did not reach its publication"),
        }
    }

    /// A runtime the publication tests build their promotion on.
    fn publication_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(4)
            .enable_all()
            .build()
            .unwrap()
    }

    /// A folder publication the blocking pool of its stopping runtime
    /// refuses answers as a task that did not return, and lets its lease go
    /// on its task: its value goes back to the claimed lane job, and a lane
    /// worker removes the stage with the tree free and no key in use. Then
    /// no stage, no fence, no lane job, and the draft pinnable.
    #[test]
    fn an_issue_job_the_pool_never_runs_goes_back_to_the_lane_without_its_lease() {
        use super::promotion_step::{set, Step};
        use crate::routes::tests::{
            driven_on_a_thread, holds_within, is_cancelled_task, HOLD_BOUND,
        };
        let runtime = publication_runtime();
        let fx = runtime.block_on(async { Promo::new() });
        let source = fx.draft(true);
        let record = Arc::new(Mutex::new(None));
        let _discard = set(fx.workspace.root(), SAVED, Step::Discard, {
            let (gate, record) = (Arc::clone(&fx.state.workspace.gate), Arc::clone(&record));
            move || {
                let name = std::thread::current().name().map(str::to_owned);
                *record.lock().unwrap() =
                    Some((name, gate.test_tree_free(), gate.test_keys_in_use()));
            }
        });
        let publication = runtime.block_on(crate::path_gate::top_level(issued_publication(
            &fx, &source,
        )));
        let handle = runtime.handle().clone();
        runtime.shutdown_background();
        let (driving, answer) =
            driven_on_a_thread(&handle, async move { parts(publication.run().await).await });
        let (status, _, body) = answer
            .recv_timeout(HOLD_BOUND)
            .expect("the publication answers");
        driving.join().unwrap();
        let clean = || {
            (
                stage_entries(&fx.path("notes")).is_empty(),
                fx.state.workspace.gate.fences().is_empty(),
                crate::bulk_transfer::test_support::active_jobs(&fx.tenant),
            )
        };
        holds_within(HOLD_BOUND, || clean() == (true, true, 0));
        let error = body["error"].as_str().unwrap_or_default().to_owned();
        let record = record.lock().unwrap().clone();
        assert!(
            status == StatusCode::INTERNAL_SERVER_ERROR
                && error
                    .strip_prefix("publish promotion task panicked: ")
                    .is_some_and(is_cancelled_task),
            "the publication answered {status} {error}"
        );
        assert!(
            record.as_ref().is_some_and(|(name, free, keys)| name
                .as_deref()
                .is_some_and(|name| name.starts_with("chan-bulk-transfer-"))
                && *free
                && *keys == 0),
            "the stage was removed as {record:?}, not by a lane worker with the tree free and no \
             key in use"
        );
        assert_eq!(
            (clean(), fx.pinnable(&source)),
            ((true, true, 0), true),
            "((no stage, no fence, the lane's active jobs), the draft pinnable)"
        );
    }

    /// A folder publication whose job and wait are both dropped lets its
    /// value go bare and then the job, as the pool's slot drops them: the
    /// lease is first in the value, so the stage is removed with the tree
    /// free and no key in use, and the job holds no lease. Then no stage
    /// and no fence.
    #[test]
    fn a_publication_dropped_with_its_job_lets_the_lease_go_before_the_stage() {
        use super::promotion_step::{set, Step};
        use crate::routes::tests::{holds_within, HOLD_BOUND};
        let runtime = publication_runtime();
        let fx = runtime.block_on(async { Promo::new() });
        let source = fx.draft(true);
        let record = Arc::new(Mutex::new(None));
        let _discard = set(fx.workspace.root(), SAVED, Step::Discard, {
            let (gate, record) = (Arc::clone(&fx.state.workspace.gate), Arc::clone(&record));
            move || *record.lock().unwrap() = Some((gate.test_tree_free(), gate.test_keys_in_use()))
        });
        let publication = runtime.block_on(crate::path_gate::top_level(issued_publication(
            &fx, &source,
        )));
        let (claimed, issued, job) = publication.into_parts();
        std::thread::spawn(move || {
            drop((issued.into_inner(), job));
            drop(claimed);
        })
        .join()
        .unwrap();
        let clean = || {
            stage_entries(&fx.path("notes")).is_empty()
                && fx.state.workspace.gate.fences().is_empty()
        };
        holds_within(HOLD_BOUND, clean);
        let record = *record.lock().unwrap();
        assert_eq!(
            (record, clean()),
            (Some((true, 0)), true),
            "((the tree free, the keys in use) at the stage's removal, no stage and no fence)"
        );
    }

    /// A draft discarded between the promotion's look at its marker and
    /// its look at the payload's file is `draft_stale`, with nothing asked
    /// of the path gate and nothing at the target.
    #[tokio::test]
    async fn a_draft_discarded_between_its_two_looks_is_stale() {
        use super::promotion_step::{set, Step};
        let fx = Promo::new();
        let source = fx.draft(false);
        let discard = Mutex::new(Some(Arc::clone(&fx.workspace)));
        let _looked = set(fx.workspace.root(), "saved.md", Step::Looked, move || {
            let workspace = discard.lock().unwrap().take();
            if let Some(workspace) = workspace {
                workspace.discard_draft("untitled").unwrap();
            }
        });
        let attempts = fx.state.workspace.gate.test_attempts();
        let (status, _, body) = answered(fx.promote(&source, "saved.md", None)).await;
        assert_eq!(
            (
                status,
                body["code"].clone(),
                body["name"].clone(),
                fx.path("saved.md").exists(),
                fx.state.workspace.gate.test_attempts() - attempts
            ),
            (
                StatusCode::CONFLICT,
                json!("draft_stale"),
                json!("untitled"),
                false,
                0
            ),
            "(the status, the code, the name, the target made, the gate's attempts)"
        );
    }

    /// A promotion whose gate began a new generation between its look at
    /// its draft's marker and its admission, the gate open: its admission is
    /// made in the generation its request was minted in, which the gate
    /// left, so it is refused at once, `path_busy` with `Retry-After: 1`
    /// as a key held past the deadline answers it, with no attempt made.
    /// The draft stays pinnable with no look of its source recorded, and
    /// nothing is at the target, nothing held.
    #[tokio::test]
    async fn a_promotion_whose_generation_moved_before_its_admission_promotes_nothing() {
        use super::promotion_step::{set, Step};
        let fx = Promo::new();
        let source = fx.draft(false);
        let gate = Arc::clone(&fx.state.workspace.gate);
        let _looked = set(fx.workspace.root(), SAVED, Step::Looked, move || {
            gate.test_advance_generation();
        });
        let attempts = fx.state.workspace.gate.test_attempts();
        let (status, retry, body) = answered(fx.promote(&source, SAVED, None)).await;
        assert_eq!(
            (
                (status, retry, body["code"].clone()),
                fx.pinnable(&source),
                fx.recorded(&source),
                fx.path(SAVED).exists(),
                fx.state.workspace.gate.test_attempts() - attempts,
                fx.clean(),
            ),
            (
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("1".to_owned()),
                    json!("path_busy")
                ),
                true,
                Vec::<&str>::new(),
                false,
                0,
                (0, true),
            ),
            "((the status, Retry-After, code), the draft pinnable, its records, the target \
             made, the gate's attempts, (keys in use, no fence))"
        );
    }

    /// A source naming the draft's folder and no file in it is refused as
    /// an empty path, its draft left pinnable.
    #[tokio::test]
    async fn a_source_naming_only_its_draft_folder_is_refused_as_empty() {
        let fx = Promo::new();
        let mut source = fx.draft(false);
        source["path"] = json!("untitled");
        let (status, _, body) = answered(fx.promote(&source, "saved.md", None)).await;
        assert_eq!(
            (
                status,
                body["code"].clone(),
                fx.path("saved.md").exists(),
                fx.pinnable(&source)
            ),
            (StatusCode::BAD_REQUEST, Value::Null, false, true),
            "(the status, the code, the target made, the draft pinnable)"
        );
    }

    /// What a folder promotion whose requested name another program took
    /// leaves.
    #[derive(Clone, Debug, PartialEq)]
    struct TakenNameLeft {
        /// The taken name's file.
        taken: Option<String>,
        /// The stem's entries, where it is there.
        stem: Option<Vec<String>>,
        /// The stages beside the stem.
        stages: Vec<String>,
        /// The draft pinnable, and no fence raised.
        let_go: bool,
        /// The origins of the stem and of each entry the draft places.
        origins: Vec<SelfWriteOrigin>,
    }

    impl TakenNameLeft {
        fn of(fx: &Promo, source: &Value) -> Self {
            let stem = fx.path("notes/saved");
            let noted = [
                "notes/saved",
                "notes/saved/draft.md",
                "notes/saved/image.png",
            ];
            Self {
                taken: std::fs::read_to_string(fx.path(SAVED)).ok(),
                stem: stem.exists().then(|| entries(&stem)),
                stages: stage_entries(&fx.path("notes")),
                let_go: fx.pinnable(source) && fx.state.workspace.gate.fences().is_empty(),
                origins: noted.iter().map(|path| fx.origin(path)).collect(),
            }
        }

        /// What a correct refusal leaves: the taken name as written, the
        /// stem as it was, no stage, the draft let go, nothing noted.
        fn expected(merge: bool) -> Self {
            Self {
                taken: Some("theirs\n".to_owned()),
                stem: merge.then(|| vec!["keep.md".to_owned()]),
                stages: Vec::new(),
                let_go: true,
                origins: vec![SelfWriteOrigin::Unnoted; 3],
            }
        }
    }

    /// A requested name another program takes while a folder promotion is
    /// staged refuses its publication as a taken name naming it, for a new
    /// folder and for a merge.
    #[tokio::test]
    async fn a_requested_name_taken_while_staged_refuses_a_folder_promotion() {
        let mut seen = Vec::new();
        for merge in [false, true] {
            let fx = Promo::new();
            if merge {
                fx.workspace.create_dir("notes/saved").unwrap();
                fx.workspace
                    .write_text("notes/saved/keep.md", "keep\n")
                    .unwrap();
            }
            let source = fx.draft(true);
            let requested = fx.path(SAVED);
            let _at = promotion_hooks::at(&fx.draft_dir(), At::Compared, move || {
                std::fs::write(requested, "theirs\n").unwrap()
            });
            let (status, _, body) = answered(fx.promote(&source, SAVED, Some("w-27"))).await;
            let named = body["error"]
                .as_str()
                .is_some_and(|error| error.contains(SAVED));
            seen.push((status, named, TakenNameLeft::of(&fx, &source)));
        }
        assert_eq!(
            seen,
            [false, true]
                .map(|merge| (StatusCode::CONFLICT, true, TakenNameLeft::expected(merge)))
                .to_vec(),
            "(the status, the name named, what is left)"
        );
    }

    /// A requested name another program takes once a folder promotion's
    /// native publication was refused, its lease shared, refuses the
    /// fallback as a taken name, for a new folder and for a merge, noting
    /// nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_requested_name_taken_before_the_fallback_refuses_a_folder_promotion() {
        use super::promotion_step::{set, Step};
        let mut seen = Vec::new();
        for merge in [false, true] {
            let fx = Promo::new();
            if merge {
                fx.workspace.create_dir("notes/saved").unwrap();
                fx.workspace
                    .write_text("notes/saved/keep.md", "keep\n")
                    .unwrap();
            }
            let source = fx.draft(true);
            let _forced = promotion_hooks::force_no_native(&fx.workspace);
            let requested = Mutex::new(Some(fx.path(SAVED)));
            let _fallback = set(fx.workspace.root(), SAVED, Step::Fallback, move || {
                let requested = requested.lock().unwrap().take();
                if let Some(requested) = requested {
                    std::fs::write(requested, "theirs\n").unwrap();
                }
            });
            let (status, _, body) = answered(fx.promote(&source, SAVED, Some("w-27"))).await;
            let named = body["error"]
                .as_str()
                .is_some_and(|error| error.contains(SAVED));
            seen.push((status, named, TakenNameLeft::of(&fx, &source)));
        }
        assert_eq!(
            seen,
            [false, true]
                .map(|merge| (StatusCode::CONFLICT, true, TakenNameLeft::expected(merge)))
                .to_vec(),
            "(the status, the name named, what is left)"
        );
    }

    /// A one-file publication whose target another writer replaced before
    /// its settle is not final: `path_changed` naming the target, the
    /// writer's bytes kept, the draft's own, the draft pinnable, the note
    /// cancelled, no announcement, no key and no fence.
    #[tokio::test]
    async fn a_publication_changed_before_its_settle_is_not_final() {
        let fx = Promo::new();
        let source = fx.draft(false);
        let mut events = fx.state.events_tx.subscribe();
        let target = fx.path(SAVED);
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Published, {
            let target = target.clone();
            move || {
                std::fs::remove_file(&target).unwrap();
                std::fs::write(&target, "theirs\n").unwrap();
            }
        });
        let (status, _, body) = answered(fx.promote(&source, SAVED, Some("w-28"))).await;
        assert_eq!(
            (
                status,
                body["code"].clone(),
                body["paths"].clone(),
                std::fs::read_to_string(&target).ok(),
                std::fs::read_to_string(fx.draft_dir().join("draft.md")).ok(),
                fx.pinnable(&source),
                fx.origin(SAVED),
                promoted_sent(&mut events),
                fx.clean()
            ),
            (
                StatusCode::CONFLICT,
                json!("path_changed"),
                json!([SAVED]),
                Some("theirs\n".to_owned()),
                Some("# draft\n".to_owned()),
                true,
                SelfWriteOrigin::Unnoted,
                false,
                (0, true)
            ),
            "(the status, the code, the paths, the target, the draft's file, the draft pinnable, \
             the target's origin, announced, (keys in use, no fence))"
        );
    }

    /// A draft discarded before its promotion retires it leaves the target
    /// published and noted: `draft_stale` naming it, the target holding the
    /// draft's bytes, nothing at the draft's name, no announcement, the
    /// retirement recorded as stale after the one look at the source, no key
    /// and no fence.
    #[tokio::test]
    async fn a_draft_gone_before_its_retirement_leaves_the_target_published() {
        let fx = Promo::new();
        let source = fx.draft(false);
        let mut events = fx.state.events_tx.subscribe();
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Settled, {
            let workspace = Arc::clone(&fx.workspace);
            move || workspace.discard_draft("untitled").unwrap()
        });
        let (status, _, body) = answered(fx.promote(&source, SAVED, Some("w-29"))).await;
        assert_eq!(
            (
                status,
                body["code"].clone(),
                body["name"].clone(),
                std::fs::read_to_string(fx.path(SAVED)).ok(),
                fx.draft_dir().exists(),
                fx.origin(SAVED),
                promoted_sent(&mut events),
                fx.recorded(&source),
                fx.clean()
            ),
            (
                StatusCode::CONFLICT,
                json!("draft_stale"),
                json!("untitled"),
                Some("# draft\n".to_owned()),
                false,
                SelfWriteOrigin::Window("w-29".into()),
                false,
                vec!["stands", "stale draft"],
                (0, true)
            ),
            "(the status, the code, the name, the target, the draft's folder, the target's origin, \
             announced, the records, (keys in use, no fence))"
        );
    }

    /// A draft its promotion cannot retire, the store's staging having
    /// become a file once the publication settled, so that nothing moves
    /// into it, leaves the target published and noted: 400 naming the draft
    /// broken and the target saved, the target holding the draft's bytes,
    /// the draft where it was and pinnable, no announcement, the retirement
    /// recorded as broken after the one look at the source, no key and no
    /// fence.
    #[tokio::test]
    async fn a_draft_its_retirement_cannot_move_is_broken_with_the_target_published() {
        let fx = Promo::new();
        let source = fx.draft(false);
        let mut events = fx.state.events_tx.subscribe();
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Settled, {
            let staging = fx.workspace.paths().drafts_staging.clone();
            move || {
                let _ = std::fs::remove_dir(&staging);
                std::fs::write(&staging, "not a folder").unwrap();
            }
        });
        let (status, _, body) = answered(fx.promote(&source, SAVED, Some("w-30"))).await;
        let named = body["error"].as_str().is_some_and(|error| {
            error.starts_with(
                "draft `untitled` is broken: saved to notes/saved.md but failed to remove draft",
            )
        });
        assert_eq!(
            (
                status,
                named,
                std::fs::read_to_string(fx.path(SAVED)).ok(),
                std::fs::read_to_string(fx.draft_dir().join("draft.md")).ok(),
                fx.pinnable(&source),
                fx.origin(SAVED),
                promoted_sent(&mut events),
                fx.recorded(&source),
                fx.clean()
            ),
            (
                StatusCode::BAD_REQUEST,
                true,
                Some("# draft\n".to_owned()),
                Some("# draft\n".to_owned()),
                true,
                SelfWriteOrigin::Window("w-30".into()),
                false,
                vec!["stands", "draft broken"],
                (0, true)
            ),
            "(the status, the error names the draft broken and the target saved: {body}, the \
             target, the draft's file, the draft pinnable, the target's origin, announced, the \
             records, (keys in use, no fence))"
        );
    }

    /// A change met while the promotion is planned names the requested
    /// path: 409 `path_changed` with no `Retry-After`.
    #[tokio::test]
    async fn a_conflict_met_while_planning_names_the_requested_path() {
        let conflict = chan_workspace::ChanError::WriteConflict {
            current_mtime_ns: None,
        };
        let (status, retry, body) = parts(super::planning_refusal(&conflict, SAVED)).await;
        assert_eq!(
            (status, retry, body["code"].clone(), body["paths"].clone()),
            (
                StatusCode::CONFLICT,
                None,
                json!("path_changed"),
                json!(["notes/saved.md"])
            ),
            "(the status, the Retry-After, the code, the paths)"
        );
    }

    /// Replace the file `path` by a new file with `text` at its name.
    fn replace_file(path: &Path, text: &str) {
        let fresh = path.with_extension("new");
        std::fs::write(&fresh, text).unwrap();
        std::fs::rename(&fresh, path).unwrap();
    }

    /// Move the folder `folder` to `aside` and put a file at its name.
    fn replace_folder_by_file(folder: &Path, aside: &Path) {
        std::fs::rename(folder, aside).unwrap();
        std::fs::write(folder, "other\n").unwrap();
    }

    /// What a rename a hook tried answered, once the hook ran.
    #[cfg(windows)]
    type Renamed = Arc<Mutex<Option<std::io::Result<()>>>>;

    /// A hook that renames the folder `folder` to `aside` and records what
    /// the rename answered, where a refusal must not end the hook's thread.
    #[cfg(windows)]
    fn renaming(folder: PathBuf, aside: PathBuf) -> (impl FnOnce() + Send + 'static, Renamed) {
        let renamed = Renamed::default();
        let hook = {
            let renamed = Arc::clone(&renamed);
            move || *renamed.lock().unwrap() = Some(std::fs::rename(&folder, &aside))
        };
        (hook, renamed)
    }

    /// Whether the rename `renamed` records is the refusal NTFS gives a
    /// rename of a folder while a handle inside it is open: a sharing
    /// violation (raw OS error 32) or access denied.
    #[cfg(windows)]
    fn refused_while_open(renamed: &Renamed) -> bool {
        matches!(
            renamed.lock().unwrap().as_ref(),
            Some(Err(refused)) if refused.raw_os_error() == Some(32)
                || refused.kind() == std::io::ErrorKind::PermissionDenied
        )
    }

    /// A folder promotion of `source` to `notes/saved.md` up to its stage,
    /// parked, by the route's own calls; and what its publication works
    /// with.
    async fn parked_promotion(
        fx: &Promo,
        source: &Value,
    ) -> (ParkedBulkJob<super::ParkedPromotion>, super::PublishJob) {
        let super::TaggedDraftPromotePayload { source, target } =
            serde_json::from_value(json!({"source": source, "target": SAVED})).unwrap();
        let (state, workspace) = (&fx.state, &fx.workspace);
        let Ok(plan) = super::plan_draft_promotion(workspace, &source, &target) else {
            panic!("fixture: the promotion is planned");
        };
        let Ok(slot) = super::promotion_slot(state).await else {
            panic!("fixture: the promotion takes a slot");
        };
        let generation = state.workspace.gate.test_generation();
        let Ok(admitted) = super::admit_with_lifecycle(state, workspace, &plan, generation).await
        else {
            panic!("fixture: the promotion is admitted");
        };
        let Ok(plan) = super::look_and_prepare(state, workspace, plan, &admitted).await else {
            panic!("fixture: the promotion is prepared");
        };
        let publish = super::PublishJob::new(
            Arc::clone(state),
            Arc::clone(workspace),
            &plan,
            source,
            fx.asker(),
        );
        let super::Admitted { lifecycle, paths } = admitted;
        let prepared = super::PreparedPromotion {
            lifecycle,
            plan,
            fenced: paths.into_fenced(),
            workspace: Arc::clone(workspace),
        };
        let resumed = slot.resume_parking(move |(), cancel| super::stage_held(prepared, cancel));
        match resumed.outcome().await {
            BulkOutcome::Done(Staged::Parked(parked)) => (parked, publish),
            _ => panic!("fixture: the promotion is staged"),
        }
    }

    /// A refused one-file promotion leaves the history of a path below its
    /// target as it was: its preparation retires nothing but the target's.
    #[tokio::test]
    async fn a_refused_file_promotion_keeps_the_history_below_its_target() {
        let fx = Promo::new();
        let below = "notes/saved.md/old.md";
        crate::path_gate::doc_sessions::seed_cold_checkpoint(
            &fx.workspace,
            below,
            b"old\n",
            None,
            3,
        );
        fx.state
            .workspace
            .docs
            .ensure_inventory(&fx.workspace)
            .await;
        let indexed = || {
            fx.state
                .workspace
                .docs
                .indexed_paths(&[SAVED.to_owned()])
                .unwrap()
                .contains(&below.to_owned())
        };
        assert!(indexed(), "fixture: the history is indexed");
        let source = fx.draft(false);
        let target = fx.path(SAVED);
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Compared, move || {
            std::fs::write(target, "theirs\n").unwrap()
        });
        let (status, _, _) = answered(fx.promote(&source, SAVED, None)).await;
        assert_eq!(
            (
                status,
                fx.workspace.read_text(SAVED).ok(),
                fx.pinnable(&source),
                indexed()
            ),
            (
                StatusCode::CONFLICT,
                Some("theirs\n".to_owned()),
                true,
                true
            ),
            "(the status, the target, the draft pinnable, the history below the target indexed)"
        );
    }

    /// An admission granted past its deadline, the key it waited for let go
    /// late, is let go and answered `path_busy`, the draft untouched.
    #[tokio::test(start_paused = true)]
    async fn a_key_let_go_past_the_deadline_admits_nothing() {
        use std::future::{poll_fn, Future};
        use std::task::Poll;
        let fx = Promo::new();
        let source = fx.draft(false);
        let id = source["draft_id"].as_str().unwrap();
        fx.state
            .workspace
            .docs
            .ensure_inventory(&fx.workspace)
            .await;
        let plan = fx.workspace.plan_promotion("untitled", id, SAVED).unwrap();
        let key = fx.state.workspace.gate.test_hold_key("notes").await;
        let mut admitting = Box::pin(crate::path_gate::top_level(super::admit_with_lifecycle(
            &fx.state,
            &fx.workspace,
            &plan,
            fx.state.workspace.gate.test_generation(),
        )));
        let waiting = poll_fn(|cx| Poll::Ready(admitting.as_mut().poll(cx).is_pending())).await;
        let users = fx.state.workspace.gate.test_users("notes");
        tokio::time::advance(ADMISSION_WAIT + Duration::from_millis(1)).await;
        drop(key);
        let code = match admitting.await {
            Ok(_) => json!("admitted"),
            Err(refused) => parts(refused).await.2["code"].clone(),
        };
        assert_eq!(
            (waiting, users, code, fx.clean(), fx.pinnable(&source)),
            (true, 2, json!("path_busy"), (0, true), true),
            "(waiting at the key, the key's users, the answer's code, (keys in use, no fence), the \
             draft pinnable)"
        );
    }

    /// A pinned draft whose pace wait is woken only past the deadline is
    /// `draft_busy` with its name: a tick answers when it was due, and the
    /// clock is past it. Nothing is held between tries or after.
    #[tokio::test(start_paused = true)]
    async fn a_pace_wait_woken_past_the_deadline_is_draft_busy() {
        let fx = Promo::new();
        let source = fx.draft(false);
        let id = source["draft_id"].as_str().unwrap();
        let pin = fx.workspace.pin_draft("untitled", id).unwrap();
        let attempts = fx.state.workspace.gate.test_attempts();
        let promoting = fx.promote(&source, SAVED, None);
        until_yielding("the promotion's first try", || {
            fx.state.workspace.gate.test_attempts() > attempts
        })
        .await;
        let between = fx.clean();
        tokio::time::advance(ADMISSION_WAIT + Duration::from_millis(1)).await;
        let (status, retry, body) = answered(promoting).await;
        drop(pin);
        assert_eq!(
            (
                between,
                status,
                retry,
                body["code"].clone(),
                body["name"].clone(),
                fx.clean()
            ),
            (
                (0, true),
                StatusCode::SERVICE_UNAVAILABLE,
                Some("1".to_owned()),
                json!("draft_busy"),
                json!("untitled"),
                (0, true)
            ),
            "((keys in use, no fence) between tries, the status, the Retry-After, the code, the \
             name, (keys in use, no fence))"
        );
    }

    /// On the real clock, a pinned draft whose promotion is polled only
    /// past its deadline is `draft_busy` with its name. The runtime's one
    /// thread is kept from right after the first try until an admission's
    /// wait past it: the deadline, an admission's wait from a start before
    /// that try, has passed by then whatever the host's load, and the
    /// promotion, which holds nothing and waits for its pace, is polled
    /// only after.
    #[tokio::test(flavor = "current_thread")]
    async fn a_pace_wait_polled_past_the_deadline_on_the_real_clock_is_draft_busy() {
        let fx = Promo::new();
        // Inventoried first, so no try of the promotion waits for it.
        fx.state
            .workspace
            .docs
            .ensure_inventory(&fx.workspace)
            .await;
        let source = fx.draft(false);
        let id = source["draft_id"].as_str().unwrap();
        let pin = fx.workspace.pin_draft("untitled", id).unwrap();
        let attempts = fx.state.workspace.gate.test_attempts();
        let promoting = fx.promote(&source, SAVED, None);
        until_yielding("the promotion's first try", || {
            fx.state.workspace.gate.test_attempts() > attempts
        })
        .await;
        std::thread::sleep(ADMISSION_WAIT + Duration::from_millis(100));
        let answer = tokio::time::timeout(HOLD, promoting)
            .await
            .expect("the promotion is answered in time")
            .unwrap();
        let (status, retry, body) = parts(answer).await;
        drop(pin);
        assert_eq!(
            (
                status,
                retry,
                body["code"].clone(),
                body["name"].clone(),
                fx.clean()
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("1".to_owned()),
                json!("draft_busy"),
                json!("untitled"),
                (0, true)
            ),
            "(the status, the Retry-After, the code, the name, (keys in use, no fence))"
        );
    }

    /// The folder that holds a one-file promotion's target, replaced by a
    /// file after the plan, is `path_changed` naming the target: the file
    /// as written, the draft pinnable, no key and no fence.
    #[tokio::test]
    async fn a_folder_replaced_by_a_file_after_the_plan_is_path_changed() {
        let fx = Promo::new();
        let source = fx.draft(false);
        let (notes, moved) = (fx.path("notes"), fx.path("moved"));
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Planned, {
            let notes = notes.clone();
            move || replace_folder_by_file(&notes, &moved)
        });
        let (status, _, body) = answered(fx.promote(&source, SAVED, None)).await;
        assert_eq!(
            (
                status,
                body["code"].clone(),
                body["paths"].clone(),
                std::fs::read_to_string(&notes).ok(),
                fx.pinnable(&source),
                fx.clean()
            ),
            (
                StatusCode::CONFLICT,
                json!("path_changed"),
                json!([SAVED]),
                Some("other\n".to_owned()),
                true,
                (0, true)
            ),
            "(the status, the code, the paths, the file at the folder's name, the draft pinnable, \
             (keys in use, no fence))"
        );
    }

    /// The folder that holds a new folder's target, replaced by a file once
    /// the draft is staged, is `path_changed` naming the target: the file as
    /// written, no stage left where the folder went, the draft pinnable, no
    /// key and no fence.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_folder_replaced_by_a_file_once_staged_is_path_changed() {
        let fx = Promo::new();
        let source = fx.draft(true);
        let (notes, moved) = (fx.path("notes"), fx.path("moved"));
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Compared, {
            let (notes, moved) = (notes.clone(), moved.clone());
            move || replace_folder_by_file(&notes, &moved)
        });
        let (status, _, body) = answered(fx.promote(&source, SAVED, None)).await;
        assert_eq!(
            (
                status,
                body["code"].clone(),
                body["paths"].clone(),
                std::fs::read_to_string(&notes).ok(),
                stage_entries(&moved),
                fx.pinnable(&source),
                fx.clean()
            ),
            (
                StatusCode::CONFLICT,
                json!("path_changed"),
                json!(["notes/saved"]),
                Some("other\n".to_owned()),
                Vec::<String>::new(),
                true,
                (0, true)
            ),
            "(the status, the code, the paths, the file at the folder's name, the stages left \
             where the folder went, the draft pinnable, (keys in use, no fence))"
        );
    }

    /// On Windows the folder that holds the target cannot be replaced once
    /// the draft is staged: the stage holds handles on it and inside it, and
    /// NTFS refuses to rename a folder while a handle inside it is open. The
    /// rename that would begin the replacement is refused, and the new
    /// folder is then published whole where it was aimed: no stage left,
    /// nothing where the rename asked, the draft retired, no key and no
    /// fence.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_folder_replaced_by_a_file_once_staged_is_path_changed() {
        let fx = Promo::new();
        let source = fx.draft(true);
        let (notes, moved) = (fx.path("notes"), fx.path("moved"));
        let (hook, renamed) = renaming(notes.clone(), moved.clone());
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Compared, hook);
        let (status, _, body) = answered(fx.promote(&source, SAVED, None)).await;
        assert!(
            refused_while_open(&renamed),
            "the rename once staged: {renamed:?}"
        );
        assert_eq!(
            (
                status,
                body["mode"].clone(),
                entries(&fx.path("notes/saved")),
                stage_entries(&notes),
                moved.exists(),
                fx.draft_dir().exists(),
                fx.clean()
            ),
            (
                StatusCode::OK,
                json!("directory_created"),
                vec!["draft.md".to_owned(), "image.png".to_owned()],
                Vec::<String>::new(),
                false,
                false,
                (0, true)
            ),
            "(the status, the mode, what the new folder holds, the stages left, a folder where \
             the rename asked, the draft's folder, (keys in use, no fence))"
        );
    }

    /// A look at the requested name that fails while every folder down to
    /// the one that holds the target still stands is answered as its own
    /// error, as the same look answers it, and not as a changed folder: the
    /// folder that holds a new folder's target made unsearchable after the
    /// plan, which fails the look under the admission, and once the draft
    /// is staged, which fails the look under the exclusive re-entry.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_look_that_fails_under_standing_folders_keeps_its_own_answer() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |mode| std::fs::Permissions::from_mode(mode);
        let mut seen = Vec::new();
        let mut expected = Vec::new();
        for at in [At::Planned, At::Compared] {
            let fx = Promo::new();
            let source = fx.draft(true);
            let notes = fx.path("notes");
            let _at = promotion_hooks::at(&fx.draft_dir(), at, {
                let notes = notes.clone();
                move || std::fs::set_permissions(&notes, mode(0o000)).unwrap()
            });
            let (status, _, body) = answered(fx.promote(&source, SAVED, None)).await;
            let privileged = std::fs::read_dir(&notes).is_ok();
            let looked = fx.workspace.classify_workspace_path(SAVED);
            std::fs::set_permissions(&notes, mode(0o755)).unwrap();
            if privileged {
                eprintln!("SKIPPED: this process reads a 0o000 directory");
                return;
            }
            let Err(error) = looked else {
                panic!("fixture: the look fails in an unsearchable folder: {looked:?}");
            };
            let (own_status, _, own_body) = parts(err_from(&error)).await;
            seen.push((at, status, body));
            expected.push((at, own_status, own_body));
        }
        assert_eq!(
            seen, expected,
            "(the step the folder was made unsearchable at, the status, the body)"
        );
    }

    /// Move the folder `folder` to `aside` and put a link to `to` at its
    /// name.
    #[cfg(unix)]
    fn replace_folder_by_link(folder: &Path, aside: &Path, to: &Path) {
        std::fs::rename(folder, aside).unwrap();
        std::os::unix::fs::symlink(to, folder).unwrap();
    }

    /// Where the links another program puts at a folder's name lead:
    /// `other.txt`, a file at the root holding `other`; a folder outside the
    /// root; and `nowhere`, which nothing makes.
    #[cfg(unix)]
    struct LinkTargets {
        outside: TempDir,
    }

    #[cfg(unix)]
    impl LinkTargets {
        fn new(fx: &Promo) -> Self {
            std::fs::write(fx.path("other.txt"), "other\n").unwrap();
            Self {
                outside: TempDir::new().unwrap(),
            }
        }

        /// Whether each is as it was made: nothing written through a link.
        fn as_made(&self, fx: &Promo) -> bool {
            holds(&fx.path("other.txt"), "other\n")
                && entries(self.outside.path()).is_empty()
                && !fx.path("nowhere").exists()
        }
    }

    /// Whether the file at `path`, through a link there, holds `text`.
    fn holds(path: &Path, text: &str) -> bool {
        std::fs::read_to_string(path).is_ok_and(|held| held == text)
    }

    /// What a promotion that another program's change met at one of its
    /// steps answers and leaves.
    #[derive(Debug, PartialEq)]
    struct Drifted {
        /// The status, the code and the paths answered.
        answer: (StatusCode, Value, Value),
        /// What the folder the change moved aside holds, stages included.
        aside: Vec<String>,
        /// Whether what the change made, and where its links lead, is as it
        /// was made: nothing published there or through a link.
        as_made: bool,
        /// The draft pinnable.
        pinnable: bool,
        /// The keys in use, and no fence raised.
        clean: (usize, bool),
    }

    impl Drifted {
        /// Promote `source` to `target` and read what it answers and
        /// leaves: the folder moved aside at `aside`, and what the change
        /// made by `as_made`.
        async fn of(
            fx: &Promo,
            source: &Value,
            target: &str,
            aside: &str,
            as_made: impl FnOnce() -> bool,
        ) -> Self {
            let (status, _, body) = answered(fx.promote(source, target, None)).await;
            Self {
                answer: (status, body["code"].clone(), body["paths"].clone()),
                aside: entries(&fx.path(aside)),
                as_made: as_made(),
                pinnable: fx.pinnable(source),
                clean: fx.clean(),
            }
        }

        /// 409 `path_changed` naming `path`; the folder moved aside holding
        /// `held` and nothing else, no stage among it; what the change made
        /// as made; the draft pinnable; no key and no fence.
        fn changed(path: &str, held: &[&str]) -> Self {
            Self {
                answer: (StatusCode::CONFLICT, json!("path_changed"), json!([path])),
                aside: held.iter().map(|name| (*name).to_owned()).collect(),
                as_made: true,
                pinnable: true,
                clean: (0, true),
            }
        }
    }

    /// The folder that holds a one-file promotion's target, replaced after
    /// the plan by a link to a file or by a link to nothing, is
    /// `path_changed` naming the target: the look at the names fails under
    /// it, and the folder opened again as the plan opened it is a link.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_folder_replaced_by_a_link_after_the_plan_is_path_changed() {
        let mut seen = Vec::new();
        let mut expected = Vec::new();
        for (case, to) in [
            ("a link to a file", "other.txt"),
            ("a link to nothing", "nowhere"),
        ] {
            let fx = Promo::new();
            let targets = LinkTargets::new(&fx);
            let source = fx.draft(false);
            let _at = promotion_hooks::at(&fx.draft_dir(), At::Planned, {
                let (notes, moved) = (fx.path("notes"), fx.path("moved"));
                move || replace_folder_by_link(&notes, &moved, Path::new(to))
            });
            let as_made = || targets.as_made(&fx);
            seen.push((
                case,
                Drifted::of(&fx, &source, SAVED, "moved", as_made).await,
            ));
            expected.push((case, Drifted::changed(SAVED, &[])));
        }
        assert_eq!(seen, expected, "(the link, what is answered and left)");
    }

    /// A folder on the way to a new folder's target, replaced by a link once
    /// the draft is staged, is `path_changed` naming the target: the folder
    /// that holds it by a link to a file or out of the root, and a folder
    /// above that by a link to a file or to itself. The look at the
    /// requested name fails under it, and the folder that holds the target
    /// does not open as the plan opened it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_folder_on_the_way_replaced_by_a_link_once_staged_is_path_changed() {
        let mut seen = Vec::new();
        let mut expected = Vec::new();
        // `None` leads to the folder outside the root.
        for (case, above, to) in [
            (
                "the folder that holds it, to a file",
                false,
                Some("other.txt"),
            ),
            ("the folder that holds it, out of the root", false, None),
            ("a folder above it, to a file", true, Some("other.txt")),
            ("a folder above it, to itself", true, Some("a")),
        ] {
            let fx = Promo::new();
            let targets = LinkTargets::new(&fx);
            let (folder, holder, aside) = if above {
                fx.workspace.create_dir("a").unwrap();
                fx.workspace.create_dir("a/notes").unwrap();
                ("a", "a/notes", "moved/notes")
            } else {
                ("notes", "notes", "moved")
            };
            let source = fx.draft(true);
            let to = to.map_or_else(|| targets.outside.path().to_path_buf(), PathBuf::from);
            let _at = promotion_hooks::at(&fx.draft_dir(), At::Compared, {
                let (folder, moved) = (fx.path(folder), fx.path("moved"));
                move || replace_folder_by_link(&folder, &moved, &to)
            });
            let requested = format!("{holder}/saved.md");
            let as_made = || targets.as_made(&fx);
            seen.push((
                case,
                Drifted::of(&fx, &source, &requested, aside, as_made).await,
            ));
            expected.push((case, Drifted::changed(&format!("{holder}/saved"), &[])));
        }
        assert_eq!(
            seen, expected,
            "(the folder and the link, what is answered and left)"
        );
    }

    /// A folder above the one that holds the target, replaced by a file or
    /// gone, is `path_changed` naming the target, for a draft of one file
    /// after the plan and for a new folder once staged: nothing published
    /// or staged where the folders went, the draft pinnable, no key and no
    /// fence.
    ///
    /// On Windows the folder above cannot be moved once the draft is
    /// staged: the stage holds handles inside it, and NTFS refuses to rename
    /// a folder while a handle inside it is open. The cases after the plan,
    /// with no handle open there, run on every platform; on Windows the move
    /// once staged, which both of its cases begin with, is refused, and the
    /// new folder is then published whole where it was aimed.
    #[tokio::test]
    async fn a_folder_above_the_targets_folder_replaced_by_a_file_or_gone_is_path_changed() {
        let mut seen = Vec::new();
        let mut expected = Vec::new();
        // NTFS refuses the moves once staged; Windows reads them below.
        for (case, companion, at, gone) in [
            ("a file, after the plan", false, At::Planned, false),
            #[cfg(unix)]
            ("a file, once staged", true, At::Compared, false),
            ("gone, after the plan", false, At::Planned, true),
            #[cfg(unix)]
            ("gone, once staged", true, At::Compared, true),
        ] {
            let fx = Promo::new();
            fx.workspace.create_dir("a").unwrap();
            fx.workspace.create_dir("a/b").unwrap();
            let source = fx.draft(companion);
            let a = fx.path("a");
            let _at = promotion_hooks::at(&fx.draft_dir(), at, {
                let (a, moved) = (a.clone(), fx.path("moved"));
                move || {
                    if gone {
                        std::fs::rename(&a, &moved).unwrap();
                    } else {
                        replace_folder_by_file(&a, &moved);
                    }
                }
            });
            let as_made = || {
                if gone {
                    !a.exists()
                } else {
                    holds(&a, "other\n")
                }
            };
            let target = "a/b/saved.md";
            seen.push((
                case,
                Drifted::of(&fx, &source, target, "moved/b", as_made).await,
            ));
            let named = if companion { "a/b/saved" } else { target };
            expected.push((case, Drifted::changed(named, &[])));
        }
        assert_eq!(
            seen, expected,
            "(what the folder above became and when, what is answered and left)"
        );
        #[cfg(windows)]
        {
            let fx = Promo::new();
            fx.workspace.create_dir("a").unwrap();
            fx.workspace.create_dir("a/b").unwrap();
            let source = fx.draft(true);
            let moved = fx.path("moved");
            let (hook, renamed) = renaming(fx.path("a"), moved.clone());
            let _at = promotion_hooks::at(&fx.draft_dir(), At::Compared, hook);
            let (status, _, body) = answered(fx.promote(&source, "a/b/saved.md", None)).await;
            assert!(
                refused_while_open(&renamed),
                "the move once staged: {renamed:?}"
            );
            assert_eq!(
                (
                    status,
                    body["mode"].clone(),
                    entries(&fx.path("a/b/saved")),
                    stage_entries(&fx.path("a/b")),
                    moved.exists(),
                    fx.draft_dir().exists(),
                    fx.clean()
                ),
                (
                    StatusCode::OK,
                    json!("directory_created"),
                    vec!["draft.md".to_owned(), "image.png".to_owned()],
                    Vec::<String>::new(),
                    false,
                    false,
                    (0, true)
                ),
                "once staged: (the status, the mode, what the new folder holds, the stages left, \
                 a folder where the move asked, the draft's folder, (keys in use, no fence))"
            );
        }
    }

    /// The folder a merge places into, replaced after the plan by a file or
    /// by a link to a file, is `path_changed` naming it: the preparation
    /// under it fails, and it is no longer a folder. The folder moved aside
    /// holds what it held, the file and the link's file are as written,
    /// nothing is staged, the draft is pinnable, no key and no fence.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_merge_whose_folder_became_a_file_or_a_link_after_the_plan_is_path_changed() {
        let mut seen = Vec::new();
        let mut expected = Vec::new();
        for (case, link) in [("a file", false), ("a link to a file", true)] {
            let fx = Promo::new();
            let targets = LinkTargets::new(&fx);
            fx.workspace.create_dir("notes/saved").unwrap();
            fx.workspace
                .write_text("notes/saved/keep.md", "keep\n")
                .unwrap();
            let source = fx.draft(true);
            let _at = promotion_hooks::at(&fx.draft_dir(), At::Planned, {
                let (stem, moved) = (fx.path("notes/saved"), fx.path("moved"));
                move || {
                    if link {
                        replace_folder_by_link(&stem, &moved, Path::new("../other.txt"));
                    } else {
                        replace_folder_by_file(&stem, &moved);
                    }
                }
            });
            let as_made = || {
                holds(&fx.path("notes/saved"), "other\n")
                    && stage_entries(&fx.path("notes")).is_empty()
                    && targets.as_made(&fx)
            };
            seen.push((
                case,
                Drifted::of(&fx, &source, SAVED, "moved", as_made).await,
            ));
            expected.push((case, Drifted::changed("notes/saved", &["keep.md"])));
        }
        assert_eq!(
            seen, expected,
            "(what the merge's folder became, what is answered and left)"
        );
    }

    /// The folder that holds a one-file promotion's target, replaced by a
    /// file or by a link to a file after the look at the names found it,
    /// is `path_changed` naming the target: the preparation fails under it,
    /// and it does not open as the plan opened it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_folder_changed_before_the_preparation_is_path_changed() {
        use super::promotion_step::{set, Step};
        let mut seen = Vec::new();
        let mut expected = Vec::new();
        for (case, link) in [("a file", false), ("a link to a file", true)] {
            let fx = Promo::new();
            let targets = LinkTargets::new(&fx);
            let source = fx.draft(false);
            let _prepare = set(fx.workspace.root(), SAVED, Step::Prepare, {
                let (notes, moved) = (fx.path("notes"), fx.path("moved"));
                move || {
                    if link {
                        replace_folder_by_link(&notes, &moved, Path::new("other.txt"));
                    } else {
                        replace_folder_by_file(&notes, &moved);
                    }
                }
            });
            let as_made = || holds(&fx.path("notes"), "other\n") && targets.as_made(&fx);
            seen.push((
                case,
                Drifted::of(&fx, &source, SAVED, "moved", as_made).await,
            ));
            expected.push((case, Drifted::changed(SAVED, &[])));
        }
        assert_eq!(
            seen, expected,
            "(what the folder became, what is answered and left)"
        );
    }

    /// A link above the target that stands since the plan and leads to a
    /// folder in the root is no change: a draft of one file and a new
    /// folder promote through it into the folder it leads to, with no key
    /// and no fence left.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_above_the_target_that_stands_since_the_plan_promotes() {
        let mut seen = Vec::new();
        let mut expected = Vec::new();
        for (companion, published) in [
            (false, "real_a/notes/saved.md"),
            (true, "real_a/notes/saved/draft.md"),
        ] {
            let fx = Promo::new();
            fx.workspace.create_dir("real_a").unwrap();
            fx.workspace.create_dir("real_a/notes").unwrap();
            std::os::unix::fs::symlink("real_a", fx.path("a")).unwrap();
            let source = fx.draft(companion);
            let (status, _, _) = answered(fx.promote(&source, "a/notes/saved.md", None)).await;
            seen.push((
                companion,
                status,
                std::fs::read_to_string(fx.path(published)).ok(),
                fx.clean(),
            ));
            let draft = Some("# draft\n".to_owned());
            expected.push((companion, StatusCode::OK, draft, (0, true)));
        }
        assert_eq!(
            seen, expected,
            "(companions, the status, what the target holds in the folder the link leads to, \
             (keys in use, no fence))"
        );
    }

    /// What a promotion refused for a draft changed since its stage leaves,
    /// for a draft of one file (`false`) and for a new folder (`true`): the
    /// target made, the stages left, the draft pinnable, the target's origin,
    /// (keys in use, no fence).
    type ChangeLeft = (bool, Vec<String>, bool, SelfWriteOrigin, (usize, bool));

    fn refused_change_left(fx: &Promo, source: &Value, companion: bool) -> ChangeLeft {
        let target = if companion { "notes/saved" } else { SAVED };
        (
            fx.path(target).exists(),
            stage_entries(&fx.path("notes")),
            fx.pinnable(source),
            fx.origin(target),
            fx.clean(),
        )
    }

    /// A draft replaced once it is staged publishes nothing: `path_changed`
    /// naming the target, for a draft of one file and for a new folder,
    /// nothing at the target, no stage, the replaced draft as written and
    /// pinnable, nothing noted.
    #[tokio::test]
    async fn a_draft_replaced_once_staged_publishes_nothing() {
        let mut seen = Vec::new();
        for companion in [false, true] {
            let fx = Promo::new();
            let source = fx.draft(companion);
            let primary = fx.draft_dir().join("draft.md");
            let _at = promotion_hooks::at(&fx.draft_dir(), At::Compared, {
                let primary = primary.clone();
                move || replace_file(&primary, "# replaced\n")
            });
            let (status, _, body) = answered(fx.promote(&source, SAVED, Some("w-a"))).await;
            seen.push((
                companion,
                status,
                body["code"].clone(),
                body["paths"].clone(),
                std::fs::read_to_string(&primary).ok(),
                refused_change_left(&fx, &source, companion),
            ));
        }
        assert_eq!(
            seen,
            [(false, SAVED), (true, "notes/saved")]
                .map(|(companion, target)| (
                    companion,
                    StatusCode::CONFLICT,
                    json!("path_changed"),
                    json!([target]),
                    Some("# replaced\n".to_owned()),
                    (false, Vec::new(), true, SelfWriteOrigin::Unnoted, (0, true))
                ))
                .to_vec(),
            "(companions, the status, the code, the paths, the draft's file, (the target made, \
             the stages left, the draft pinnable, the target's origin, (keys in use, no fence)))"
        );
    }

    /// A companion added to a draft once it is staged publishes nothing:
    /// `path_changed` naming the target, for a draft of one file and for a
    /// new folder, nothing at the target, no stage, the companion in the
    /// draft and the draft pinnable, nothing noted.
    #[tokio::test]
    async fn a_companion_added_once_staged_publishes_nothing() {
        let mut seen = Vec::new();
        for companion in [false, true] {
            let fx = Promo::new();
            let source = fx.draft(companion);
            let added = fx.draft_dir().join("added.txt");
            let _at = promotion_hooks::at(&fx.draft_dir(), At::Compared, {
                let added = added.clone();
                move || std::fs::write(added, "added\n").unwrap()
            });
            let (status, _, body) = answered(fx.promote(&source, SAVED, Some("w-b"))).await;
            seen.push((
                companion,
                status,
                body["code"].clone(),
                body["paths"].clone(),
                std::fs::read_to_string(&added).ok(),
                refused_change_left(&fx, &source, companion),
            ));
        }
        assert_eq!(
            seen,
            [(false, SAVED), (true, "notes/saved")]
                .map(|(companion, target)| (
                    companion,
                    StatusCode::CONFLICT,
                    json!("path_changed"),
                    json!([target]),
                    Some("added\n".to_owned()),
                    (false, Vec::new(), true, SelfWriteOrigin::Unnoted, (0, true))
                ))
                .to_vec(),
            "(companions, the status, the code, the paths, the companion, (the target made, the \
             stages left, the draft pinnable, the target's origin, (keys in use, no fence)))"
        );
    }

    /// Give the draft in the folder `draft` another lifetime, as a draft
    /// deleted and made again at its name has: another marker at its name.
    fn another_lifetime(draft: &Path) {
        let marker = format!("v1:{}\n", "0".repeat(64));
        replace_file(&draft.join(".chan-draft-id"), &marker);
    }

    /// A draft given another lifetime once it is staged publishes nothing:
    /// `draft_stale` with its name, for a draft of one file and for a new
    /// folder; nothing at the target, no stage, the draft's file as it was,
    /// nothing noted, no key and no fence.
    #[tokio::test]
    async fn a_draft_given_another_lifetime_once_staged_is_draft_stale() {
        let mut seen = Vec::new();
        for companion in [false, true] {
            let fx = Promo::new();
            let source = fx.draft(companion);
            let _at = promotion_hooks::at(&fx.draft_dir(), At::Compared, {
                let draft = fx.draft_dir();
                move || another_lifetime(&draft)
            });
            let (status, _, body) = answered(fx.promote(&source, SAVED, Some("w-l"))).await;
            let target = if companion { "notes/saved" } else { SAVED };
            seen.push((
                companion,
                status,
                body["code"].clone(),
                body["name"].clone(),
                fx.path(target).exists(),
                stage_entries(&fx.path("notes")),
                std::fs::read_to_string(fx.draft_dir().join("draft.md")).ok(),
                fx.origin(target),
                fx.recorded(&source),
                fx.clean(),
            ));
        }
        assert_eq!(
            seen,
            [false, true]
                .map(|companion| (
                    companion,
                    StatusCode::CONFLICT,
                    json!("draft_stale"),
                    json!("untitled"),
                    false,
                    Vec::<String>::new(),
                    Some("# draft\n".to_owned()),
                    SelfWriteOrigin::Unnoted,
                    vec!["changed"],
                    (0, true)
                ))
                .to_vec(),
            "(companions, the status, the code, the name, the target made, the stages left, the \
             draft's file, the target's origin, the records, (keys in use, no fence))"
        );
    }

    /// A draft replaced while its folder promotion waits between two
    /// exclusive re-entries, the first answered busy, publishes nothing:
    /// `path_changed` once that first re-entry ends, with the key still
    /// held; no stem, no stage, the replaced draft as written and pinnable,
    /// no fence, nothing noted.
    #[tokio::test(start_paused = true)]
    async fn a_draft_replaced_between_two_reentries_publishes_nothing() {
        let fx = Promo::new();
        let source = fx.draft(true);
        let primary = fx.draft_dir().join("draft.md");
        let (hook, held) = holding();
        let _at = promotion_hooks::at(&fx.draft_dir(), At::Compared, hook);
        let promoting = fx.promote(&source, SAVED, Some("w-r"));
        held.reached().await;
        let key = fx.state.workspace.gate.test_hold_key("notes").await;
        let attempts = fx.state.workspace.gate.test_attempts();
        held.release();
        until_yielding("the promotion's first re-entry", || {
            fx.state.workspace.gate.test_attempts() > attempts
        })
        .await;
        replace_file(&primary, "# replaced\n");
        let first = tokio::time::Instant::now();
        let (status, _, body) = answered_within(ADMISSION_WAIT * 5, promoting).await;
        let waited = first.elapsed();
        drop(key);
        assert_eq!(
            (
                status,
                body["code"].clone(),
                (ADMISSION_WAIT..ADMISSION_WAIT * 2).contains(&waited),
                fx.path("notes/saved").exists(),
                stage_entries(&fx.path("notes")),
                std::fs::read_to_string(&primary).ok(),
                fx.pinnable(&source),
                fx.state.workspace.gate.fences().is_empty(),
                fx.origin("notes/saved"),
                fx.recorded(&source)
            ),
            (
                StatusCode::CONFLICT,
                json!("path_changed"),
                true,
                false,
                Vec::<String>::new(),
                Some("# replaced\n".to_owned()),
                true,
                true,
                SelfWriteOrigin::Unnoted,
                vec!["stands", "changed"]
            ),
            "(the status, the code, answered once the first re-entry ended: {waited:?}, the stem \
             made, the stages left, the draft's file, the draft pinnable, no fence, the stem's \
             origin, the records)"
        );
    }

    /// What a promotion whose draft changed after its publication and
    /// before its retirement answers and leaves.
    #[derive(Debug, PartialEq)]
    struct KeptChange {
        /// The answer's status, code, paths, target, primary, draft and
        /// error.
        answer: Value,
        /// The published primary file.
        published: Option<String>,
        /// The draft pinnable.
        pinnable: bool,
        /// The target's origin.
        origin: SelfWriteOrigin,
        /// A `promoted` frame sent.
        announced: bool,
        /// The promotion's records, each in a word ([`Promo::recorded`]).
        records: Vec<&'static str>,
        /// The keys in use, and no fence raised.
        clean: (usize, bool),
    }

    impl KeptChange {
        /// The target and the primary a draft of one file (`false`) or a
        /// new folder (`true`) publishes.
        fn published(companion: bool) -> (&'static str, &'static str) {
            if companion {
                ("notes/saved", "notes/saved/draft.md")
            } else {
                (SAVED, SAVED)
            }
        }

        /// Promote a draft of one file (`false`) or with a companion
        /// (`true`) for the window `w`, `change` made to the draft's folder
        /// once its publication settled: what it answers and leaves, and the
        /// fixture.
        async fn of(
            companion: bool,
            w: &str,
            change: impl FnOnce(&Path) + Send + 'static,
        ) -> (Self, Promo) {
            let fx = Promo::new();
            let source = fx.draft(companion);
            let mut events = fx.state.events_tx.subscribe();
            let _at = promotion_hooks::at(&fx.draft_dir(), At::Settled, {
                let draft = fx.draft_dir();
                move || change(&draft)
            });
            let (status, _, body) = answered(fx.promote(&source, SAVED, Some(w))).await;
            let (target, primary) = Self::published(companion);
            let kept = Self {
                answer: json!({
                    "status": status.as_u16(),
                    "code": body["code"],
                    "paths": body["paths"],
                    "target": body["target"],
                    "primary": body["primary"],
                    "draft": body["draft"],
                    "error": body["error"],
                }),
                published: std::fs::read_to_string(fx.path(primary)).ok(),
                pinnable: fx.pinnable(&source),
                origin: fx.origin(target),
                announced: promoted_sent(&mut events),
                records: fx.recorded(&source),
                clean: fx.clean(),
            };
            (kept, fx)
        }

        /// What a correct promotion answers and leaves: 409 naming the
        /// target published and the draft kept, the target holding the
        /// draft as staged and noted for `w`, the draft pinnable, nothing
        /// announced, the retirement recorded as kept after the one look at
        /// the source, no key and no fence.
        fn expected(companion: bool, w: &str) -> Self {
            let (target, primary) = Self::published(companion);
            Self {
                answer: json!({
                    "status": 409,
                    "code": "draft_changed_after_publish",
                    "paths": [target],
                    "target": target,
                    "primary": primary,
                    "draft": "untitled",
                    "error": format!(
                        "saved to {target}, but draft untitled changed before retirement and was \
                         kept"
                    ),
                }),
                published: Some("# draft\n".to_owned()),
                pinnable: true,
                origin: SelfWriteOrigin::Window(w.to_owned()),
                announced: false,
                records: vec!["stands", "kept changed"],
                clean: (0, true),
            }
        }
    }

    /// A draft replaced after its promotion published it and before it was
    /// retired is kept: 409 `draft_changed_after_publish` naming the target
    /// published and the draft kept, for a draft of one file and for a new
    /// folder; the target holds the draft as staged and is noted, the draft
    /// holds the replacement and is pinnable, nothing is announced.
    #[tokio::test]
    async fn a_draft_replaced_before_its_retirement_is_kept_and_named() {
        let mut seen = Vec::new();
        let mut expected = Vec::new();
        for companion in [false, true] {
            let (kept, fx) = KeptChange::of(companion, "w-c", |draft| {
                replace_file(&draft.join("draft.md"), "# replaced\n")
            })
            .await;
            let draft = std::fs::read_to_string(fx.draft_dir().join("draft.md")).ok();
            seen.push((companion, kept, draft));
            let replaced = Some("# replaced\n".to_owned());
            expected.push((companion, KeptChange::expected(companion, "w-c"), replaced));
        }
        assert_eq!(
            seen, expected,
            "(companions, what is answered and left, the draft's file)"
        );
    }

    /// A companion added to a draft after its promotion published it and
    /// before it was retired is kept: 409 `draft_changed_after_publish`, for
    /// a draft of one file and for a new folder; the target holds the draft
    /// as staged, without the companion, and is noted, the draft holds the
    /// companion and is pinnable, nothing is announced.
    #[tokio::test]
    async fn a_companion_added_before_its_retirement_is_kept_and_named() {
        let mut seen = Vec::new();
        let mut expected = Vec::new();
        for companion in [false, true] {
            let (kept, fx) = KeptChange::of(companion, "w-d", |draft| {
                std::fs::write(draft.join("added.txt"), "added\n").unwrap()
            })
            .await;
            let added = (
                std::fs::read_to_string(fx.draft_dir().join("added.txt")).ok(),
                fx.path("notes/added.txt").exists() || fx.path("notes/saved/added.txt").exists(),
            );
            seen.push((companion, kept, added));
            let added = (Some("added\n".to_owned()), false);
            expected.push((companion, KeptChange::expected(companion, "w-d"), added));
        }
        assert_eq!(
            seen, expected,
            "(companions, what is answered and left, (the draft's companion, the companion \
             published))"
        );
    }

    /// The answer for a draft kept under another name than its own names
    /// the kept draft, in its words and as `draft`, beside the target and
    /// the primary published. No route test makes the two names differ, so
    /// the answer is asked for directly.
    #[tokio::test]
    async fn a_draft_kept_under_another_name_is_answered_by_that_name() {
        let report = chan_workspace::DraftPromoteReport {
            name: "untitled".to_owned(),
            target_path: "notes/saved".to_owned(),
            primary_path: "notes/saved/draft.md".to_owned(),
            mode: chan_workspace::DraftPromoteMode::DirectoryCreated,
        };
        let answer = super::kept_after_publication(&report, "untitled-kept");
        assert_eq!(
            parts(answer).await,
            (
                StatusCode::CONFLICT,
                None,
                json!({
                    "error": "saved to notes/saved, but draft untitled-kept changed before \
                              retirement and was kept",
                    "code": "draft_changed_after_publish",
                    "paths": ["notes/saved"],
                    "target": "notes/saved",
                    "primary": "notes/saved/draft.md",
                    "draft": "untitled-kept",
                })
            ),
            "(the status, the Retry-After, the body)"
        );
    }

    /// A provisional folder let go while a promotion looks at its names
    /// refuses it as `path_busy`: the promotion marks the provisional
    /// folders before that look, so a release during it is seen. Nothing is
    /// published and the draft is pinnable.
    #[tokio::test]
    async fn a_provisional_folder_let_go_during_the_look_refuses_the_promotion() {
        use super::promotion_step::{set, Step};
        let fx = Promo::new();
        let source = fx.draft(false);
        let hold = Mutex::new(Some(
            fx.state.workspace.provisional.hold(&["notes".to_owned()]),
        ));
        let _names = set(fx.workspace.root(), SAVED, Step::Names, move || {
            let hold = hold.lock().unwrap().take();
            drop(hold);
        });
        let (status, retry, body) = answered(fx.promote(&source, SAVED, None)).await;
        assert_eq!(
            (
                status,
                retry,
                body["code"].clone(),
                fx.path(SAVED).exists(),
                fx.pinnable(&source),
                fx.clean()
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("1".to_owned()),
                json!("path_busy"),
                false,
                true,
                (0, true)
            ),
            "(the status, the Retry-After, the code, the target made, the draft pinnable, (keys in \
             use, no fence))"
        );
    }

    /// A folder promotion notes for the requesting window what it places:
    /// a new folder its stem, a merge each entry it places in the stem and
    /// not the stem itself.
    #[tokio::test]
    async fn a_folder_promotion_notes_what_it_places_for_its_window() {
        let mut seen = Vec::new();
        for merge in [false, true] {
            let fx = Promo::new();
            if merge {
                fx.workspace.create_dir("notes/saved").unwrap();
            }
            let source = fx.draft(true);
            let (status, _, body) = answered(fx.promote(&source, SAVED, Some("w-n"))).await;
            let origins = [
                "notes/saved",
                "notes/saved/draft.md",
                "notes/saved/image.png",
            ]
            .map(|path| fx.origin(path));
            seen.push((merge, status, body["mode"].clone(), origins));
        }
        let (noted, unnoted) = (
            SelfWriteOrigin::Window("w-n".to_owned()),
            SelfWriteOrigin::Unnoted,
        );
        assert_eq!(
            seen,
            vec![
                (
                    false,
                    StatusCode::OK,
                    json!("directory_created"),
                    [noted.clone(), unnoted.clone(), unnoted.clone()]
                ),
                (
                    true,
                    StatusCode::OK,
                    json!("directory_merged"),
                    [unnoted, noted.clone(), noted]
                ),
            ],
            "(a merge, the status, the mode, the origins of the stem and of each entry)"
        );
    }

    /// A folder promotion busy at its last re-entry, whose stage the
    /// blocking pool of its stopping runtime never removes, gives its value
    /// back to the claimed lane job: a lane worker removes the stage with
    /// the tree free and no key in use. `path_busy`, then no stage, no
    /// fence, no lane job, and the draft pinnable.
    #[test]
    fn an_expiry_the_pool_never_runs_goes_back_to_the_lane() {
        use super::promotion_step::{set, Step};
        use crate::routes::tests::{driven_on_a_thread, holds_within, HOLD_BOUND};
        let runtime = publication_runtime();
        let fx = runtime.block_on(async { Promo::new() });
        let source = fx.draft(true);
        let record = Arc::new(Mutex::new(None));
        let _discard = set(fx.workspace.root(), SAVED, Step::Discard, {
            let (gate, record) = (Arc::clone(&fx.state.workspace.gate), Arc::clone(&record));
            move || {
                let name = std::thread::current().name().map(str::to_owned);
                *record.lock().unwrap() =
                    Some((name, gate.test_tree_free(), gate.test_keys_in_use()));
            }
        });
        let (parked, publish) =
            runtime.block_on(crate::path_gate::top_level(parked_promotion(&fx, &source)));
        let handle = runtime.handle().clone();
        runtime.shutdown_background();
        let (driving, answer) = driven_on_a_thread(&handle, async move {
            parts(super::expire(parked, &publish).await).await
        });
        let (status, retry, body) = answer.recv_timeout(HOLD_BOUND).expect("the expiry answers");
        driving.join().unwrap();
        let clean = || {
            (
                stage_entries(&fx.path("notes")).is_empty(),
                fx.state.workspace.gate.fences().is_empty(),
                crate::bulk_transfer::test_support::active_jobs(&fx.tenant),
            )
        };
        holds_within(HOLD_BOUND, || clean() == (true, true, 0));
        let record = record.lock().unwrap().clone();
        let by_lane = record.as_ref().is_some_and(|(name, free, keys)| {
            name.as_deref()
                .is_some_and(|name| name.starts_with("chan-bulk-transfer-"))
                && *free
                && *keys == 0
        });
        assert_eq!(
            (
                status,
                retry,
                body["code"].clone(),
                by_lane,
                clean(),
                fx.pinnable(&source)
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("1".to_owned()),
                json!("path_busy"),
                true,
                (true, true, 0),
                true
            ),
            "(the status, the Retry-After, the code, the stage removed by a lane worker with the \
             tree free and no key in use: {record:?}, (no stage, no fence, the lane's active \
             jobs), the draft pinnable)"
        );
    }

    /// The rows of the draft routes that run one typed operation each,
    /// through the tenant's own router over a real workspace: what a request
    /// leaves in the gate's records, what an admit another tenant minted is
    /// answered, what a request its extractor rejects leaves behind, and
    /// what a gate that moved on after the mint refuses. No flusher,
    /// reconciler or reaper runs on these tenants, so a tenant's logs hold
    /// what its requests did and nothing else.
    mod typed_ops {
        use std::sync::atomic::AtomicUsize;

        use super::*;
        use crate::path_gate::endpoint::{
            PostDiagramsNew, PostDraftsDiscard, PostDraftsNew, PostDraftsPromote,
        };
        use crate::path_gate::http::test_support::{issued, minted_admit, request_admissions};
        use crate::path_gate::http::Issued;
        use crate::path_gate::top_level;
        use crate::path_gate::witness::{AdmissionRecord, Step};
        use crate::routes::drafts::TaggedDraftSourcePayload;
        use crate::routes::files::MutationWindowQuery;

        /// One change to the draft store a request asks for, at a row that
        /// admits no path.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Change {
            /// `POST /api/drafts/new`.
            Note,
            /// `POST /api/diagrams/new`.
            Diagram,
            /// `POST /api/drafts/discard` of a draft named by a file of it
            /// and its lifetime id.
            Discard,
            /// `POST /api/drafts/discard` of a broken draft named by its
            /// bare name alone.
            DiscardBroken,
        }

        const EVERY_CHANGE: [Change; 4] = [
            Change::Note,
            Change::Diagram,
            Change::Discard,
            Change::DiscardBroken,
        ];

        /// What a reset or an import that came after a request's mint did
        /// to the gate.
        #[derive(Clone, Copy, Debug)]
        enum Moved {
            NewGeneration,
            Closed,
        }

        impl Moved {
            fn on(self, gate: &PathGate) {
                match self {
                    Self::NewGeneration => gate.test_advance_generation(),
                    Self::Closed => gate.test_close(),
                }
            }
        }

        /// The names in the folder `dir`, sorted; none where it is absent.
        fn names_in(dir: &Path) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect();
            names.sort();
            names
        }

        /// One `POST` through the tenant's own router, with `body` as its
        /// JSON where one is given.
        async fn post(state: &Arc<AppState>, uri: &str, body: Option<String>) -> Response {
            let request = Request::post(uri).header(header::AUTHORIZATION, "Bearer secret");
            let request = match body {
                Some(body) => request
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body)),
                None => request.body(Body::empty()),
            };
            crate::router(Arc::clone(state))
                .oneshot(request.unwrap())
                .await
                .unwrap()
        }

        /// A served workspace as a change meets it: empty for a create, and
        /// holding the draft `untitled` for a discard, without its marker
        /// where the discard is of a broken draft.
        struct Store {
            app: RouteTestApp,
            workspace: Arc<chan_workspace::Workspace>,
            change: Change,
            /// The lifetime id the store's draft was made with.
            id: Option<String>,
        }

        impl Store {
            fn meeting(change: Change) -> Self {
                let app = route_test_app();
                let workspace = app.state.workspace.test_workspace().unwrap();
                let id = match change {
                    Change::Note | Change::Diagram => None,
                    Change::Discard | Change::DiscardBroken => Some(
                        workspace
                            .create_draft("untitled", "draft.md", "# draft\n")
                            .unwrap(),
                    ),
                };
                if change == Change::DiscardBroken {
                    std::fs::remove_file(workspace.drafts_dir().join("untitled/.chan-draft-id"))
                        .unwrap();
                }
                Self {
                    app,
                    workspace,
                    change,
                    id,
                }
            }

            /// The change's route, and its JSON body where it has one.
            fn request(&self) -> (&'static str, Option<Value>) {
                match self.change {
                    Change::Note => ("/api/drafts/new", None),
                    Change::Diagram => ("/api/diagrams/new", None),
                    Change::Discard => (
                        "/api/drafts/discard",
                        Some(json!({"source": {
                            "root": "draft",
                            "path": "untitled/draft.md",
                            "draft_id": self.id,
                        }})),
                    ),
                    Change::DiscardBroken => (
                        "/api/drafts/discard",
                        Some(json!({"source": {"root": "draft", "path": "untitled"}})),
                    ),
                }
            }

            /// The change, asked for by one request through the tenant's
            /// own router.
            async fn ask(&self) -> Response {
                let (uri, body) = self.request();
                post(&self.app.state, uri, body.map(|body| body.to_string())).await
            }

            /// The names in the drafts directory, and how many entries the
            /// drafts trash holds.
            fn holds(&self) -> (Vec<String>, usize) {
                (
                    names_in(self.workspace.drafts_dir()),
                    names_in(&self.workspace.paths().drafts_trash).len(),
                )
            }

            /// What the store holds as its change meets it.
            fn as_met(&self) -> (Vec<String>, usize) {
                match self.change {
                    Change::Note | Change::Diagram => (Vec::new(), 0),
                    Change::Discard | Change::DiscardBroken => (vec!["untitled".to_owned()], 0),
                }
            }

            /// What the store holds once its change is applied.
            fn as_changed(&self) -> (Vec<String>, usize) {
                match self.change {
                    Change::Note | Change::Diagram => (vec!["untitled".to_owned()], 0),
                    Change::Discard | Change::DiscardBroken => (Vec::new(), 1),
                }
            }

            /// Move the gate as `moved` says each time an operation of this
            /// tenant reaches `at`, and count the times.
            fn move_gate_at(&self, at: Step, moved: Moved) -> Arc<AtomicUsize> {
                let count = Arc::new(AtomicUsize::new(0));
                self.app.state.workspace.gate.test_witness().on_step({
                    let gate = Arc::downgrade(&self.app.state.workspace.gate);
                    let count = Arc::clone(&count);
                    move |step: Step| {
                        if step == at {
                            moved.on(&gate.upgrade().expect("the tenant's gate"));
                            count.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                });
                count
            }

            /// The store is as its change met it, a draft the change named
            /// by its lifetime keeps that lifetime and takes a pin, and
            /// the gate's records hold nothing.
            fn assert_untouched(&self, name: &str) {
                assert_eq!(self.holds(), self.as_met(), "{name}");
                if self.change == Change::Discard {
                    let id = self.id.as_deref().expect("the store's draft");
                    assert_eq!(
                        self.workspace.draft_id("untitled").ok().as_deref(),
                        Some(id),
                        "{name}: the draft's lifetime"
                    );
                    assert!(
                        self.workspace.pin_draft("untitled", id).is_ok(),
                        "{name}: the draft takes a pin"
                    );
                }
                let log = self.app.state.workspace.gate.test_witness();
                assert_eq!(log.effects(), [], "{name}");
                assert_eq!(log.admissions(), [], "{name}");
            }

            /// `response` is the gate's refusal of a request that was
            /// minted, 503 `path_busy` with `Retry-After: 1`, and the store
            /// is untouched ([`Self::assert_untouched`]).
            async fn assert_refused_as_busy(&self, response: Response, name: &str) {
                let minted = issued(&response);
                let (status, retry, body) = parts(response).await;
                assert_eq!(
                    (status, retry.as_deref(), &body["code"]),
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Some("1"),
                        &json!("path_busy")
                    ),
                    "{name}: {body}"
                );
                assert!(minted.ticket, "{name}: the request was minted");
                self.assert_untouched(name);
            }
        }

        /// The tenant's records hold `effect` alone, under `nonce` and in
        /// `generation`, and no admission of a path.
        fn assert_one_record(state: &AppState, nonce: Nonce, generation: u64, effect: Effect) {
            let log = state.workspace.gate.test_witness();
            let record = EffectRecord {
                nonce,
                generation,
                effect,
            };
            assert_eq!(log.effects_of(nonce), std::slice::from_ref(&record));
            assert_eq!(log.effects(), [record], "no effect of another request");
            assert_eq!(log.admissions(), [], "the operation admits no path");
        }

        /// What an operation answers an admit that is not its tenant's own.
        async fn assert_identity_refused(response: Response) {
            let (status, _, body) = parts(response).await;
            assert_eq!(
                (status, body),
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": "operation identity mismatch"})
                )
            );
        }

        /// A note or a diagram made through the tenant's own router: its
        /// answer, the draft on disk under the lifetime answered with its
        /// seed, the request's one record under its nonce in the generation
        /// it was minted in, and no path admitted.
        async fn a_create_is_witnessed(change: Change, leaf: &str, seed: &str, op: OpId) {
            let store = Store::meeting(change);
            let generation = store.app.state.workspace.gate.test_generation();
            let response = store.ask().await;
            let minted = issued(&response);
            let (status, _, body) = parts(response).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(minted.ticket, "the row holds a ticket");
            let id = store.workspace.draft_id("untitled").unwrap();
            let path = format!("untitled/{leaf}");
            assert_eq!(
                body,
                json!({
                    "path": path,
                    "name": "untitled",
                    "primary": {"root": "draft", "path": path, "draft_id": id},
                })
            );
            assert_eq!(
                store
                    .workspace
                    .draft_files()
                    .unwrap()
                    .read_text_with_stat(&path, &id)
                    .unwrap()
                    .0,
                seed
            );
            assert_eq!(store.holds(), store.as_changed());
            assert_one_record(
                &store.app.state,
                minted.nonce,
                generation,
                Effect::Sidecar {
                    op,
                    draft: "untitled".to_owned(),
                    id,
                },
            );
        }

        #[tokio::test]
        async fn a_draft_create_writes_its_one_sidecar_record_and_admits_no_path() {
            a_create_is_witnessed(
                Change::Note,
                "draft.md",
                NEW_DRAFT_CONTENT,
                OpId::DraftCreate,
            )
            .await;
        }

        #[tokio::test]
        async fn a_diagram_create_writes_its_one_sidecar_record_and_admits_no_path() {
            a_create_is_witnessed(
                Change::Diagram,
                "untitled.excalidraw",
                NEW_DIAGRAM_CONTENT,
                OpId::DiagramCreate,
            )
            .await;
        }

        /// A draft discarded through the tenant's own router, by a file of
        /// it and its lifetime id and, broken, by its bare name: 204, the
        /// draft in the drafts trash, the request's one record under its
        /// nonce, naming the lifetime the request named or none, and no
        /// path admitted. A lifetime the request named is retired.
        #[tokio::test]
        async fn a_draft_discard_writes_its_one_sidecar_record_and_admits_no_path() {
            for change in [Change::Discard, Change::DiscardBroken] {
                let store = Store::meeting(change);
                let generation = store.app.state.workspace.gate.test_generation();
                let response = store.ask().await;
                let minted = issued(&response);
                assert_eq!(response.status(), StatusCode::NO_CONTENT, "{change:?}");
                assert!(minted.ticket, "{change:?}: the row holds a ticket");
                assert_eq!(store.holds(), store.as_changed(), "{change:?}");
                let named = match change {
                    Change::Discard => store.id.clone().expect("the store's draft"),
                    _ => String::new(),
                };
                if change == Change::Discard {
                    assert!(
                        matches!(
                            store.workspace.pin_draft("untitled", &named),
                            Err(ChanError::StaleDraft { .. })
                        ),
                        "the discarded lifetime takes no pin"
                    );
                }
                assert_one_record(
                    &store.app.state,
                    minted.nonce,
                    generation,
                    Effect::Sidecar {
                        op: OpId::DraftDiscard,
                        draft: "untitled".to_owned(),
                        id: named,
                    },
                );
            }
        }

        /// Two tenants in one generation: a create's admit one minted,
        /// handed to the other's operation, is refused as an invariant
        /// broken, with no draft made by either and nothing recorded. The
        /// tenant's own admit, minted the same way, makes the draft.
        #[tokio::test]
        async fn a_draft_create_refuses_an_admit_another_tenant_minted() {
            const NEW: &str = "/api/drafts/new";
            let (ours, theirs) = (Store::meeting(Change::Note), Store::meeting(Change::Note));
            let (state, their_state) = (&ours.app.state, &theirs.app.state);
            assert_eq!(
                state.workspace.gate.test_generation(),
                their_state.workspace.gate.test_generation()
            );
            let input = || {
                (
                    MutationWindowQuery::default(),
                    crate::extract::Bytes::default(),
                )
            };
            let foreign = minted_admit::<PostDraftsNew>(their_state, NEW, input()).await;
            let response = top_level(state.workspace.op_draft_create(state, foreign)).await;
            assert_identity_refused(response).await;
            ours.assert_untouched("ours");
            theirs.assert_untouched("theirs");

            let own = minted_admit::<PostDraftsNew>(state, NEW, input()).await;
            let response = top_level(state.workspace.op_draft_create(state, own)).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(ours.holds(), ours.as_changed());
        }

        /// Two tenants in one generation: a create's admit the tenant
        /// minted itself, handed to its own operation with the other
        /// tenant's state, is refused as an invariant broken before the
        /// cell is looked at: neither store makes a draft and neither gate
        /// records anything. The same admit's like, with the tenant's own
        /// state, makes the tenant's draft. No route hands an operation
        /// another tenant's state; the test does.
        #[tokio::test]
        async fn a_draft_create_runs_on_no_other_tenants_state() {
            const NEW: &str = "/api/drafts/new";
            let (ours, theirs) = (Store::meeting(Change::Note), Store::meeting(Change::Note));
            let (state, their_state) = (&ours.app.state, &theirs.app.state);
            assert_eq!(
                state.workspace.gate.test_generation(),
                their_state.workspace.gate.test_generation()
            );
            let input = || {
                (
                    MutationWindowQuery::default(),
                    crate::extract::Bytes::default(),
                )
            };
            let own = minted_admit::<PostDraftsNew>(state, NEW, input()).await;
            let response = top_level(state.workspace.op_draft_create(their_state, own)).await;
            assert_identity_refused(response).await;
            ours.assert_untouched("ours");
            theirs.assert_untouched("theirs");

            let own = minted_admit::<PostDraftsNew>(state, NEW, input()).await;
            let response = top_level(state.workspace.op_draft_create(state, own)).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(ours.holds(), ours.as_changed());
            theirs.assert_untouched("theirs, once ours made its draft");
        }

        /// A diagram's admit another tenant minted is refused with no draft
        /// made; the tenant's own makes it.
        #[tokio::test]
        async fn a_diagram_create_refuses_an_admit_another_tenant_minted() {
            const NEW: &str = "/api/diagrams/new";
            let (ours, theirs) = (
                Store::meeting(Change::Diagram),
                Store::meeting(Change::Diagram),
            );
            let (state, their_state) = (&ours.app.state, &theirs.app.state);
            assert_eq!(
                state.workspace.gate.test_generation(),
                their_state.workspace.gate.test_generation()
            );
            let foreign =
                minted_admit::<PostDiagramsNew>(their_state, NEW, MutationWindowQuery::default())
                    .await;
            let response = top_level(state.workspace.op_diagram_create(state, foreign)).await;
            assert_identity_refused(response).await;
            ours.assert_untouched("ours");
            theirs.assert_untouched("theirs");

            let own =
                minted_admit::<PostDiagramsNew>(state, NEW, MutationWindowQuery::default()).await;
            let response = top_level(state.workspace.op_diagram_create(state, own)).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(ours.holds(), ours.as_changed());
        }

        /// A discard's admit another tenant minted, naming this tenant's
        /// draft, is refused: the draft stays, with its lifetime, and takes
        /// a pin. The tenant's own admit discards it.
        #[tokio::test]
        async fn a_draft_discard_refuses_an_admit_another_tenant_minted() {
            const DISCARD: &str = "/api/drafts/discard";
            let (ours, theirs) = (
                Store::meeting(Change::Discard),
                Store::meeting(Change::Discard),
            );
            let (state, their_state) = (&ours.app.state, &theirs.app.state);
            assert_eq!(
                state.workspace.gate.test_generation(),
                their_state.workspace.gate.test_generation()
            );
            let id = ours.id.clone().expect("the store's draft");
            let input = || {
                (
                    MutationWindowQuery::default(),
                    TaggedDraftSourcePayload {
                        source: FileIdentity::draft("untitled/draft.md".to_owned(), id.clone()),
                    },
                )
            };
            let foreign = minted_admit::<PostDraftsDiscard>(their_state, DISCARD, input()).await;
            let response = top_level(state.workspace.op_draft_discard(state, foreign)).await;
            assert_identity_refused(response).await;
            ours.assert_untouched("ours");
            theirs.assert_untouched("theirs");

            let own = minted_admit::<PostDraftsDiscard>(state, DISCARD, input()).await;
            let response = top_level(state.workspace.op_draft_discard(state, own)).await;
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            assert_eq!(ours.holds(), ours.as_changed());
        }

        /// A discard whose body is not JSON passed its row's mint and is
        /// refused by the body's extractor: the context it was issued is
        /// dropped unused, so nothing is discarded, recorded or admitted.
        #[tokio::test]
        async fn a_discard_with_a_malformed_body_is_minted_and_does_nothing() {
            let store = Store::meeting(Change::Discard);
            let state = &store.app.state;
            let response = post(state, "/api/drafts/discard", Some("{".to_owned())).await;
            let minted = issued(&response);
            let (status, _, body) = parts(response).await;
            assert_eq!(
                (status, body),
                (
                    StatusCode::BAD_REQUEST,
                    json!({"error": "the request body is not valid JSON"})
                )
            );
            assert!(
                minted.ticket,
                "the request held its row's ticket when its body was refused"
            );
            store.assert_untouched("a malformed body");
        }

        /// A create whose query names a file root that is none passed its
        /// row's mint and is refused by the query's extractor: no draft is
        /// made, and nothing is recorded or admitted.
        #[tokio::test]
        async fn a_create_with_a_malformed_query_is_minted_and_does_nothing() {
            for change in [Change::Note, Change::Diagram] {
                let store = Store::meeting(change);
                let (uri, _) = store.request();
                let uri = format!("{uri}?root=nowhere");
                let response = post(&store.app.state, &uri, None).await;
                let minted = issued(&response);
                let (status, _, body) = parts(response).await;
                assert_eq!(
                    (status, body),
                    (
                        StatusCode::BAD_REQUEST,
                        json!({"error": "the query string does not match what this route accepts"})
                    ),
                    "{change:?}"
                );
                assert!(minted.ticket, "{change:?}: the request was minted");
                store.assert_untouched(&format!("{change:?}"));
            }
        }

        /// A gate that left the request's generation, or closed, between
        /// the mint and the operation's first look at it: each row answers
        /// 503 `path_busy` with `Retry-After: 1`, changes nothing in the
        /// draft store and writes no record.
        #[tokio::test]
        async fn a_gate_that_moved_before_the_cell_is_read_refuses_each_draft_row() {
            for change in EVERY_CHANGE {
                for moved in [Moved::NewGeneration, Moved::Closed] {
                    let name = format!("{change:?}, {moved:?}");
                    let store = Store::meeting(change);
                    // After the mint, the row's extraction and the admit's
                    // verification, before the operation looks at the gate.
                    let count = store.move_gate_at(Step::Verified, moved);
                    let response = store.ask().await;
                    assert_eq!(count.load(Ordering::SeqCst), 1, "{name}");
                    store.assert_refused_as_busy(response, &name).await;
                }
            }
        }

        /// A request minted before a reset's first fence, whose operation
        /// looks at the cell once the reset holds it, the reset having come
        /// before the operation's first look at the gate or between that
        /// look and its read of the cell. Where the reset has closed the
        /// gate into a new generation the request's sample is stale, and it
        /// is told so, 503 `path_busy`, the held cell notwithstanding.
        /// Where it has not, the request meets the held cell in its own
        /// generation and is answered by the cell, as it was before its row
        /// held a ticket. Neither changes the draft store.
        #[tokio::test]
        async fn a_held_cell_never_hides_a_draft_rows_stale_generation() {
            for change in EVERY_CHANGE {
                for (at, fenced) in [
                    (Step::Verified, true),
                    (Step::Judged, true),
                    (Step::Verified, false),
                    (Step::Judged, false),
                ] {
                    let name = format!("{change:?}, at {at:?}, fenced {fenced}");
                    let store = Store::meeting(change);
                    let held = Arc::new(Mutex::new(None));
                    store.app.state.workspace.gate.test_witness().on_step({
                        let cell = Arc::clone(&store.app.state.workspace.cell);
                        let gate = Arc::downgrade(&store.app.state.workspace.gate);
                        let held = Arc::clone(&held);
                        move |step: Step| {
                            if step != at {
                                return;
                            }
                            // What a reset does first: the cell's write
                            // guard, then its first fence, which closes the
                            // gate into a new generation.
                            let guard = Arc::clone(&cell)
                                .try_write_owned()
                                .expect("the cell is free");
                            if fenced {
                                let gate = gate.upgrade().expect("the tenant's gate");
                                gate.test_close();
                                gate.test_advance_generation();
                            }
                            *held.lock().unwrap() = Some(guard);
                        }
                    });
                    let response = store.ask().await;
                    assert!(
                        held.lock().unwrap().is_some(),
                        "{name}: the reset took the cell after the mint"
                    );
                    if fenced {
                        store.assert_refused_as_busy(response, &name).await;
                        continue;
                    }
                    let minted = issued(&response);
                    let (status, retry, body) = parts(response).await;
                    assert_eq!(
                        (status, retry.as_deref(), body),
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Some("1"),
                            json!({"error": crate::error::WORKSPACE_BUSY})
                        ),
                        "{name}: a held cell in the request's own generation"
                    );
                    assert!(minted.ticket, "{name}: the request was minted");
                    store.assert_untouched(&name);
                }
            }
        }

        /// A gate that left the request's generation, or closed, between
        /// the operation's read of the cell and its write: the work's last
        /// judge refuses it, 503 `path_busy` with `Retry-After: 1`, with
        /// no draft made and none discarded. A discard that had closed its
        /// draft lets it go unretired: the draft keeps its lifetime and
        /// takes a pin again.
        #[tokio::test]
        async fn a_gate_that_moved_between_the_cell_and_the_write_refuses_each_draft_row() {
            for change in EVERY_CHANGE {
                for moved in [Moved::NewGeneration, Moved::Closed] {
                    let name = format!("{change:?}, {moved:?}");
                    let store = Store::meeting(change);
                    let count = store.move_gate_at(Step::Released, moved);
                    let response = store.ask().await;
                    assert_eq!(
                        count.load(Ordering::SeqCst),
                        1,
                        "{name}: the work came to its write once"
                    );
                    store.assert_refused_as_busy(response, &name).await;
                }
            }
        }

        const PROMOTE: &str = "/api/drafts/promote";

        /// A promotion's answer and what its row's mint issued it, waited
        /// for by yielding.
        async fn answered_minted(
            promoting: tokio::task::JoinHandle<Response>,
        ) -> (Issued, StatusCode, Value) {
            until_yielding("the promotion is answered", || promoting.is_finished()).await;
            let response = promoting.await.unwrap();
            let minted = issued(&response);
            let (status, _, body) = parts(response).await;
            (minted, status, body)
        }

        /// The two records of a promotion that published the draft
        /// `untitled` of the lifetime `id` and removed it: its one look at
        /// the source, which stood, and the retirement.
        fn looked_and_retired(id: &str) -> Vec<Effect> {
            vec![
                Effect::SourceCheck {
                    draft: "untitled".to_owned(),
                    id: id.to_owned(),
                    stands: true,
                },
                Effect::Retirement {
                    draft: "untitled".to_owned(),
                    id: id.to_owned(),
                    outcome: RetirementOutcome::Retired,
                },
            ]
        }

        /// The gate's records hold `effects` in order, each under the nonce
        /// of `minted`'s request and in `generation`, and none of another
        /// request.
        fn assert_records(state: &AppState, minted: Issued, generation: u64, effects: Vec<Effect>) {
            let log = state.workspace.gate.test_witness();
            let records: Vec<EffectRecord> = effects
                .into_iter()
                .map(|effect| EffectRecord {
                    nonce: minted.nonce,
                    generation,
                    effect,
                })
                .collect();
            assert_eq!(log.effects_of(minted.nonce), records);
            assert_eq!(log.effects(), records, "no record of another request");
        }

        /// A folder keeps its stage between exclusive attempts. Each retry
        /// must check the same source and the last refusal must release it.
        #[tokio::test]
        async fn a_promotions_admissions_carry_its_request_and_refused_at_any_it_publishes_nothing()
        {
            for (folder, count) in [(false, 1), (true, 2)] {
                for k in 0..=count {
                    let fx = Promo::new();
                    let source = fx.draft(folder);
                    let id = source["draft_id"].as_str().unwrap();
                    let draft_names = names_in(&fx.draft_dir());
                    let gate = &fx.state.workspace.gate;
                    let generation = gate.test_generation();
                    let log = gate.test_witness();
                    let keys = if folder {
                        vec!["notes", "notes/saved", SAVED]
                    } else {
                        vec!["notes", SAVED]
                    };
                    let create = AdmissionRecord {
                        op: Op::Create,
                        keys: keys.into_iter().map(str::to_owned).collect(),
                        generation,
                    };
                    if k != 0 {
                        log.refuse_admissions(k, None);
                    }
                    let response = fx.promote(&source, SAVED, Some("w-f")).await.unwrap();
                    let minted = issued(&response);
                    let admitted = if k == 0 { count } else { k - 1 };
                    assert_eq!(
                        request_admissions::<PostDraftsPromote>(
                            log,
                            0,
                            &response,
                            OpId::PromoteDraft,
                            None
                        ),
                        vec![create; admitted],
                        "folder={folder}, k={k}"
                    );
                    let (status, retry, body) = parts(response).await;
                    if k == 0 {
                        assert_eq!(status, StatusCode::OK, "{body}");
                        assert_records(&fx.state, minted, generation, looked_and_retired(id));
                        assert!(!fx.draft_dir().exists());
                        let target = if folder {
                            "notes/saved/draft.md"
                        } else {
                            SAVED
                        };
                        assert_eq!(std::fs::read(fx.path(target)).unwrap(), b"# draft\n");
                    } else {
                        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
                        assert_eq!(retry.as_deref(), Some("1"));
                        assert_eq!(body["code"], "path_busy");
                        let checks = if k == 2 { PUBLISH_ADMISSIONS } else { 0 };
                        assert_eq!(gate.test_attempts(), 1 + checks);
                        assert_records(
                            &fx.state,
                            minted,
                            generation,
                            vec![
                                Effect::SourceCheck {
                                    draft: "untitled".into(),
                                    id: id.into(),
                                    stands: true,
                                };
                                checks
                            ],
                        );
                        assert_eq!(names_in(&fx.path("")), ["notes"]);
                        assert_eq!(names_in(&fx.path("notes")), Vec::<String>::new());
                        assert!(fx.pinnable(&source));
                        assert_eq!(names_in(&fx.draft_dir()), draft_names);
                        assert_eq!(
                            std::fs::read(fx.draft_dir().join("draft.md")).unwrap(),
                            b"# draft\n"
                        );
                        if folder {
                            assert_eq!(
                                std::fs::read(fx.draft_dir().join("image.png")).unwrap(),
                                [1, 2, 3]
                            );
                        }
                    }
                    assert_eq!(fx.clean(), (0, true));
                }
            }
        }

        /// A draft of one file promoted through the tenant's own router. It
        /// admits once, a create over the target it claims and, by its
        /// exact key, the folder that holds the target. It looks at the
        /// draft's source once, before its publication, and retires the
        /// draft after it: at the publication the admission and the look
        /// are recorded and the retirement is not. Both records are under
        /// the request's nonce, the target holds the draft, and the draft
        /// is gone.
        #[tokio::test]
        async fn a_file_promotion_admits_its_target_once_checks_its_source_and_retires() {
            let fx = Promo::new();
            let source = fx.draft(false);
            let id = source["draft_id"].as_str().unwrap();
            let generation = fx.state.workspace.gate.test_generation();
            let at_publication = Arc::new(Mutex::new(None));
            let _published = promotion_hooks::at(&fx.draft_dir(), At::Published, {
                let (state, seen) = (Arc::clone(&fx.state), Arc::clone(&at_publication));
                move || {
                    let log = state.workspace.gate.test_witness();
                    *seen.lock().unwrap() = Some((log.admissions().len(), log.effects().len()));
                }
            });
            let (minted, status, body) =
                answered_minted(fx.promote(&source, SAVED, Some("w-f"))).await;
            assert_eq!(
                (
                    status,
                    body["mode"].clone(),
                    body["primary"]["path"].clone()
                ),
                (StatusCode::OK, json!("file"), json!(SAVED)),
                "{body}"
            );
            assert!(minted.ticket, "the row holds a ticket");
            assert_eq!(
                *at_publication.lock().unwrap(),
                Some((1, 1)),
                "(the admissions, the records) at the publication"
            );
            assert_eq!(
                std::fs::read_to_string(fx.path(SAVED)).ok().as_deref(),
                Some("# draft\n")
            );
            assert!(!fx.draft_dir().exists(), "the draft is retired");
            assert_eq!(
                fx.state.workspace.gate.test_witness().admissions(),
                [AdmissionRecord {
                    op: Op::Create,
                    keys: vec!["notes".to_owned(), SAVED.to_owned()],
                    generation,
                }]
            );
            assert_records(&fx.state, minted, generation, looked_and_retired(id));
            assert_eq!(fx.clean(), (0, true), "(the keys in use, no fence)");
        }

        /// A draft with a companion promoted through the tenant's own
        /// router, into a new folder. It admits a create over the stem and
        /// the requested name it claims and, by its exact key, the folder
        /// that holds them; at its stage that admission is recorded and
        /// turned into its fences, with no key in use and the tree free,
        /// and the source is not looked at yet. It then looks at the
        /// draft's source once and re-enters its sealed keys exclusive, the
        /// second admission, over the same keys: at the publication both
        /// admissions and the look are recorded. The retirement follows.
        /// Both records are under the request's nonce, the stem holds the
        /// draft, and the draft is gone.
        #[tokio::test]
        async fn a_folder_promotion_admits_stages_under_its_fences_and_reenters_exclusive() {
            let fx = Promo::new();
            let source = fx.draft(true);
            let id = source["draft_id"].as_str().unwrap();
            let generation = fx.state.workspace.gate.test_generation();
            let at_stage = Arc::new(Mutex::new(None));
            let _staged = promotion_hooks::at(&fx.draft_dir(), At::Staged, {
                let (state, seen) = (Arc::clone(&fx.state), Arc::clone(&at_stage));
                move || {
                    let (gate, log) = (&state.workspace.gate, state.workspace.gate.test_witness());
                    *seen.lock().unwrap() = Some((
                        log.admissions().len(),
                        log.effects().len(),
                        gate.test_keys_in_use(),
                        gate.test_tree_free(),
                    ));
                }
            });
            let at_publication = Arc::new(Mutex::new(None));
            let _published = promotion_hooks::at(&fx.draft_dir(), At::Published, {
                let (state, seen) = (Arc::clone(&fx.state), Arc::clone(&at_publication));
                move || {
                    let log = state.workspace.gate.test_witness();
                    *seen.lock().unwrap() = Some((log.admissions().len(), log.effects().len()));
                }
            });
            let (minted, status, body) =
                answered_minted(fx.promote(&source, SAVED, Some("w-g"))).await;
            assert_eq!(
                (status, body["mode"].clone()),
                (StatusCode::OK, json!("directory_created")),
                "{body}"
            );
            assert!(minted.ticket, "the row holds a ticket");
            assert_eq!(
                (*at_stage.lock().unwrap(), *at_publication.lock().unwrap()),
                (Some((1, 0, 0, true)), Some((2, 1))),
                "((the admissions, the records, the keys in use, the tree free) at the stage, \
                 (the admissions, the records) at the publication)"
            );
            assert_eq!(
                (
                    std::fs::read_to_string(fx.path("notes/saved/draft.md")).ok(),
                    fx.path("notes/saved/image.png").exists(),
                    fx.draft_dir().exists()
                ),
                (Some("# draft\n".to_owned()), true, false),
                "(the stem's primary, its companion, the draft's folder)"
            );
            let keys: Vec<String> = ["notes", "notes/saved", SAVED].map(str::to_owned).to_vec();
            assert_eq!(
                fx.state.workspace.gate.test_witness().admissions(),
                [
                    AdmissionRecord {
                        op: Op::Create,
                        keys: keys.clone(),
                        generation,
                    },
                    AdmissionRecord {
                        op: Op::Create,
                        keys,
                        generation,
                    },
                ],
                "the admission, then the exclusive re-entry of its sealed keys"
            );
            assert_records(&fx.state, minted, generation, looked_and_retired(id));
            assert_eq!(fx.clean(), (0, true), "(the keys in use, no fence)");
        }

        /// Two tenants in one generation: a promotion's admit one minted,
        /// naming the other's draft, handed to the other's operation, is
        /// refused as an invariant broken: nothing is admitted, looked at or
        /// published by either, and the draft takes a pin. The tenant's own
        /// admit, minted the same way, promotes the draft.
        #[tokio::test]
        async fn another_tenants_admit_promotes_nothing() {
            let (ours, theirs) = (Promo::new(), Promo::new());
            assert_eq!(
                ours.state.workspace.gate.test_generation(),
                theirs.state.workspace.gate.test_generation()
            );
            let source = ours.draft(false);
            let input = || {
                let payload: TaggedDraftPromotePayload =
                    serde_json::from_value(json!({"source": source, "target": SAVED})).unwrap();
                (MutationWindowQuery::default(), payload)
            };
            let foreign = minted_admit::<PostDraftsPromote>(&theirs.state, PROMOTE, input()).await;
            let response =
                top_level(ours.state.workspace.op_promote_draft(&ours.state, foreign)).await;
            assert_identity_refused(response).await;
            for fx in [&ours, &theirs] {
                let log = fx.state.workspace.gate.test_witness();
                assert_eq!(log.admissions(), []);
                assert_eq!(log.effects(), []);
                assert!(!fx.path(SAVED).exists(), "nothing is published");
            }
            assert!(ours.pinnable(&source), "the draft takes a pin");

            let own = minted_admit::<PostDraftsPromote>(&ours.state, PROMOTE, input()).await;
            let response = top_level(ours.state.workspace.op_promote_draft(&ours.state, own)).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                std::fs::read_to_string(ours.path(SAVED)).ok().as_deref(),
                Some("# draft\n")
            );
        }

        /// A promotion whose body is not JSON passed its row's mint and is
        /// refused by the body's extractor: the context it was issued is
        /// dropped unused, so nothing is admitted, looked at or published,
        /// and the draft takes a pin.
        #[tokio::test]
        async fn a_promotion_with_a_malformed_body_admits_nothing() {
            let fx = Promo::new();
            let source = fx.draft(false);
            let response = post(&fx.state, PROMOTE, Some("{".to_owned())).await;
            let minted = issued(&response);
            let (status, _, body) = parts(response).await;
            assert_eq!(
                (status, body),
                (
                    StatusCode::BAD_REQUEST,
                    json!({"error": "the request body is not valid JSON"})
                )
            );
            assert!(
                minted.ticket,
                "the request held its row's ticket when its body was refused"
            );
            let log = fx.state.workspace.gate.test_witness();
            assert_eq!(log.admissions(), [], "a rejected request admits nothing");
            assert_eq!(log.effects(), []);
            assert!(!fx.path(SAVED).exists(), "nothing is published");
            assert!(fx.pinnable(&source), "the draft takes a pin");
        }
    }
}

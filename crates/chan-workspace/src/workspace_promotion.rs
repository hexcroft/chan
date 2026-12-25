// The promotion facade of `Workspace`: a draft moved into the user root in
// separate calls (plan, stage, publish, settle, retire), so a caller can take
// its own locks between them, hold the draft store's serial for the scan and
// the retirement alone, and keep the publication itself to a number of
// renames the draft's top level bounds.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use cap_std::fs::Dir;

use super::{Workspace, WorkspacePath};
use crate::draft_store::Retirement;
use crate::drafts::{self, DraftPromoteMode, DraftPromoteReport, PromotionTarget};
use crate::error::{ChanError, Result};
use crate::file_identity::{dir_at, dir_node, open_dir_at, FileId, NodeId};
use crate::fs_ops;
use crate::no_replace::{self, Placed, Seal, SealedPublication};
use crate::rooted_fs::RootedFs;

/// What a promotion makes at its target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromotionMode {
    /// The draft is one file, which takes the target's name. Reported as
    /// [`DraftPromoteMode::File`].
    File,
    /// The draft has companions and nothing has the stem's name: the whole
    /// draft becomes a new folder there by one rename. Reported as
    /// [`DraftPromoteMode::DirectoryCreated`].
    NewFolder,
    /// The draft has companions and the stem is a folder: each top-level
    /// entry of the draft is placed inside it. Reported as
    /// [`DraftPromoteMode::DirectoryMerged`].
    MergeFolder,
}

impl PromotionMode {
    fn reported(self) -> DraftPromoteMode {
        match self {
            Self::File => DraftPromoteMode::File,
            Self::NewFolder => DraftPromoteMode::DirectoryCreated,
            Self::MergeFolder => DraftPromoteMode::DirectoryMerged,
        }
    }
}

/// A promotion [`Workspace::plan_promotion`] planned: where the draft goes,
/// in which mode, and the identities the later calls check again (each
/// entry of the draft, the folder that holds the target, a merge's target
/// folder, the draft's lifetime). It holds no handle and does nothing when
/// dropped; a plan is a look, and what it saw can change until
/// [`Workspace::publish_promotion`] has checked it.
///
/// Every path is relative to the workspace root, its components joined by
/// `/` as [`fs_ops::rel_path_text`] spells them, so a caller can use them as
/// lock keys:
///
/// - in every mode, [`requested_path`](Self::requested_path);
/// - as a [`PromotionMode::File`], [`target_path`](Self::target_path);
/// - as a [`PromotionMode::NewFolder`], [`stem_path`](Self::stem_path) and
///   everything below it;
/// - as a [`PromotionMode::MergeFolder`], [`stem_path`](Self::stem_path)
///   itself, and `stem_path/<entry>` with everything below it for each of
///   [`top_entries`](Self::top_entries);
/// - the folder that holds the target, [`parent_path`](Self::parent_path),
///   which must exist: no call of a promotion makes it.
#[derive(Debug)]
pub struct PromotionPlan {
    scan: drafts::DraftScan,
    lifetime_id: String,
    requested: String,
    target: String,
    target_abs: PathBuf,
    parent: String,
    parent_node: NodeId,
    mode: PromotionMode,
    /// The folder a merge places into, as the plan found it at the target.
    merge_into: Option<NodeId>,
    top_names: Vec<OsString>,
    top_entries: Vec<String>,
    identities: drafts::TreeIdentities,
}

impl PromotionPlan {
    /// The draft's name.
    pub fn name(&self) -> &str {
        &self.scan.inspection().name
    }

    /// The draft's lifetime ID: the one [`Workspace::plan_promotion`] was
    /// given and found in the draft's marker.
    pub fn lifetime_id(&self) -> &str {
        &self.lifetime_id
    }

    /// The file path the caller chose.
    pub fn requested_path(&self) -> &str {
        &self.requested
    }

    /// What the promotion publishes: the chosen file for a draft of one
    /// file, the stem folder for a draft with companions.
    pub fn target_path(&self) -> &str {
        &self.target
    }

    /// The folder that holds the target; empty for the root.
    pub fn parent_path(&self) -> &str {
        &self.parent
    }

    pub fn mode(&self) -> PromotionMode {
        self.mode
    }

    /// The folder a draft with companions goes to, named after the chosen
    /// file's stem; `None` for a draft of one file.
    pub fn stem_path(&self) -> Option<&str> {
        match self.mode {
            PromotionMode::File => None,
            PromotionMode::NewFolder | PromotionMode::MergeFolder => Some(&self.target),
        }
    }

    /// The names of the draft's top-level entries, sorted: what a merge
    /// places in the stem folder, one publication each.
    pub fn top_entries(&self) -> &[String] {
        &self.top_entries
    }

    /// How many files and folders the draft holds, at any depth.
    pub fn entry_count(&self) -> usize {
        self.identities.len()
    }

    /// The bytes of the draft's files together, as the plan's scan read
    /// their lengths.
    pub fn total_size(&self) -> u64 {
        self.scan.inspection().total_size
    }

    /// Check that the folder that holds the target is still the one this
    /// plan saw, for a caller that looks between the calls of a promotion:
    /// the folder is opened again through `workspace`'s root handle as
    /// [`Workspace::stage_promotion`] opens it, and closed before this
    /// answers. `Ok` while its path reaches that same real folder: the
    /// folder's own name is opened without following a link, so a link
    /// there is a change wherever it leads, while a link above it is
    /// followed, and only where the path then leads counts. A path that no
    /// longer reaches that folder, with a folder on it gone or replaced or
    /// a link on it leading to no folder, out of the root or through a
    /// loop of links, and a root whose path no longer names its handle, is a
    /// change since the plan, `WriteConflict { current_mtime_ns: None }`.
    /// An open that fails for any other reason, a permission denied among
    /// them, is its own error and never a conflict, and a lost root is the
    /// root's loss, as every call of a promotion answers them.
    pub fn verify_target_parent(&self, workspace: &Workspace) -> Result<()> {
        workspace
            .open_planned_target(self)
            .map(drop)
            .map_err(|error| workspace.root_loss_or(error))
    }

    fn changed() -> ChanError {
        ChanError::WriteConflict {
            current_mtime_ns: None,
        }
    }
}

/// The private copy of a draft beside its target, removed when it drops.
enum Stage {
    /// A temporary file in the target's parent, for a draft of one file.
    File(fs_ops::AtomicWriteTemp<Box<Dir>>),
    /// A stage directory in the target's parent holding the draft's tree
    /// under [`drafts::STAGED_TREE`], for a draft with companions.
    Folder(fs_ops::AtomicWriteStage),
}

/// What a stage was when [`Workspace::stage_promotion`] finished it.
enum StageSeal {
    File(FileId),
    Folder {
        /// The stage directory, at its name in the target's parent.
        stage: NodeId,
        /// The staged tree, at its name in the stage directory.
        tree: NodeId,
        entries: FolderSeal,
    },
}

enum FolderSeal {
    /// The staged tree, published by one rename.
    Whole(Seal),
    /// Each top-level entry of the staged tree, by name, in the order a
    /// merge publishes them.
    Entries(SealedEntries),
}

type SealedEntries = Vec<(OsString, Seal)>;

struct Staged {
    plan: PromotionPlan,
    target: PromotionTarget,
    stage: Stage,
    /// `None` once a publication from the stage failed: the stage may have
    /// lost entries, and nothing more is published from it.
    seal: Option<StageSeal>,
}

/// A draft [`Workspace::stage_promotion`] copied beside its target, under a
/// hidden name no listing shows, with the handle of the target's parent.
/// Dropping it removes the copy, which costs as much as the copy holds:
/// drop it, or call [`Workspace::discard_promotion`], where blocking is
/// allowed and no lock is held that others wait on.
pub struct StagedPromotion(Box<Staged>);

impl StagedPromotion {
    pub fn plan(&self) -> &PromotionPlan {
        &self.0.plan
    }
}

impl std::fmt::Debug for StagedPromotion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagedPromotion")
            .field("target", &self.0.plan.target)
            .field("mode", &self.0.plan.mode)
            .field("sealed", &self.0.seal.is_some())
            .finish_non_exhaustive()
    }
}

/// A draft [`Workspace::publish_promotion`] placed at its target and has
/// not yet made durable. It holds the handles of what it placed and does
/// no I/O when dropped: dropped without
/// [`settle_promotion`](Workspace::settle_promotion), the target stays as
/// placed, unsynced, and the draft stays too.
pub struct PublishedPromotion {
    plan: PromotionPlan,
    target: PromotionTarget,
    /// The folder a merge placed its entries in.
    base: Option<Dir>,
    placed: Vec<Placed>,
}

impl PublishedPromotion {
    pub fn plan(&self) -> &PromotionPlan {
        &self.plan
    }

    /// [`PromotionPlan::target_path`].
    pub fn target_path(&self) -> &str {
        &self.plan.target
    }

    pub fn mode(&self) -> PromotionMode {
        self.plan.mode
    }
}

impl std::fmt::Debug for PublishedPromotion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublishedPromotion")
            .field("target", &self.plan.target)
            .field("mode", &self.plan.mode)
            .field("placed", &self.placed)
            .finish_non_exhaustive()
    }
}

/// A promotion [`Workspace::settle_promotion`] made durable, whose draft is
/// still in the store. It holds no handle and does nothing when dropped:
/// dropped without [`retire_promoted_draft`](Workspace::retire_promoted_draft),
/// the draft stays beside its published copy.
#[derive(Debug)]
pub struct SettledPromotion {
    plan: PromotionPlan,
}

impl SettledPromotion {
    pub fn plan(&self) -> &PromotionPlan {
        &self.plan
    }

    /// [`PromotionPlan::target_path`].
    pub fn target_path(&self) -> &str {
        &self.plan.target
    }

    pub fn mode(&self) -> PromotionMode {
        self.plan.mode
    }
}

/// What [`Workspace::retire_promoted_draft`] did with the draft of a
/// promotion whose target is published and final.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromotionRetirement {
    /// The draft was what the promotion read, and it is removed: its
    /// lifetime is retired in this `Workspace`.
    Retired(DraftPromoteReport),
    /// The draft changed after the promotion read it, an entry written,
    /// replaced, added or removed, and it is kept, live, as the draft
    /// `kept_name`: at its own name, or at a new one beside it where
    /// something took its name meanwhile. Its lifetime is not retired. The
    /// target holds what the promotion copied.
    KeptChanged {
        report: DraftPromoteReport,
        kept_name: String,
    },
}

/// What [`Workspace::publish_promotion`] may do where the filesystem has no
/// rename that refuses an existing destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishArm {
    /// Only that rename: without it nothing is placed and the answer is
    /// [`PromotionRefusal::NeedsShared`]. The publication is then one
    /// rename per top-level entry placed, whatever the draft holds.
    NativeOnly,
    /// The fallbacks of a no-replace publication too, which place a folder
    /// entry by entry, and a file by a copy where the filesystem has no
    /// hard links: work that grows with the draft.
    AllowFallback,
}

/// Why [`Workspace::publish_promotion`] published nothing. Either way the
/// stage comes back with it: the publication never removes it.
#[derive(Debug)]
pub enum PromotionRefusal {
    /// [`PublishArm::NativeOnly`] was asked and the native rename is
    /// unavailable. Nothing was placed and the stage is whole: call again
    /// with [`PublishArm::AllowFallback`].
    NeedsShared(StagedPromotion),
    /// A check or a placement was refused, and what the call had placed is
    /// taken back. The stage is only good to drop or discard.
    Failed {
        error: ChanError,
        staged: StagedPromotion,
    },
}

impl std::fmt::Display for PromotionRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NeedsShared(staged) => write!(
                f,
                "{} needs a publication that may place entry by entry: this filesystem has no \
                 rename that refuses an existing destination",
                staged.plan().target_path()
            ),
            Self::Failed { error, .. } => error.fmt(f),
        }
    }
}

// A failed refusal shows its error as its own text, so it names no source:
// a report that walks the chain would print that error twice.
impl std::error::Error for PromotionRefusal {}

/// How a placement ended when it did not fail.
enum Placement {
    Done(Vec<Placed>),
    /// The native rename is unavailable, nothing was placed, and the seal
    /// is back in the stage.
    NoNativeArm,
}

impl Workspace {
    /// Plan the promotion of the draft `name`, of the lifetime
    /// `lifetime_id`, to the file path `target_rel` the caller chose. A
    /// draft of one file goes to that path; a draft with companions goes to
    /// a folder named after the chosen file's stem, new when nothing has
    /// that name, merged into when a folder has it.
    ///
    /// The draft store's serial is held while the draft is scanned and
    /// released before this answers; nothing else is held, and the plan
    /// holds no handle. A draft that is gone, or whose marker is gone or
    /// holds another ID, is `StaleDraft`. A target that exists, a stem that
    /// is not a folder, and an entry of the draft already in a stem folder
    /// are `PathAlreadyExists`; a draft with companions needs the chosen
    /// file to be editable text and absent. The folder that holds the
    /// target must exist.
    pub fn plan_promotion(
        &self,
        name: &str,
        lifetime_id: &str,
        target_rel: &str,
    ) -> Result<PromotionPlan> {
        self.plan_promotion_of(name, Some(lifetime_id), target_rel)
    }

    /// [`plan_promotion`](Self::plan_promotion); without `lifetime_id` the
    /// plan takes the lifetime its scan finds in the draft's marker.
    pub(super) fn plan_promotion_of(
        &self,
        name: &str,
        lifetime_id: Option<&str>,
        target_rel: &str,
    ) -> Result<PromotionPlan> {
        let (requested, _) = self.resolve_write_target(target_rel)?;
        let (scan, identities) = self.draft_store()?.scan_for_promotion(name, lifetime_id)?;
        if let Some(id) = scan.id() {
            self.draft_operations.observe_id(name, id);
        }
        let target = if scan.inspection().has_attachments {
            if !fs_ops::is_editable_text(&requested) {
                return Err(ChanError::NotEditableText(requested));
            }
            if !matches!(
                self.classify_workspace_path(&requested)?,
                WorkspacePath::Missing
            ) {
                return Err(ChanError::PathAlreadyExists(requested));
            }
            let chosen = Path::new(&requested);
            let stem = chosen
                .file_stem()
                .and_then(|name| name.to_str())
                .filter(|name| !name.is_empty())
                .ok_or(ChanError::PathEmpty)?;
            let parent = chosen.parent().ok_or(ChanError::PathEmpty)?;
            fs_ops::rel_path_text(&parent.join(stem))
        } else {
            requested.clone()
        };
        let (target, target_abs) = self.resolve_write_target(&target)?;
        let plan = self
            .plan_at(scan, identities, requested, target, target_abs)
            .map_err(|error| self.root_loss_or(error))?;
        #[cfg(any(test, feature = "test-hooks"))]
        promotion_hooks::run(plan.scan.src(), promotion_hooks::Step::Planned);
        Ok(plan)
    }

    /// The part of a plan that looks at the target: its parent's identity,
    /// the mode, and a merge's target and preflight. The parent's handle is
    /// closed before this answers.
    fn plan_at(
        &self,
        scan: drafts::DraftScan,
        identities: drafts::TreeIdentities,
        requested: String,
        target: String,
        target_abs: PathBuf,
    ) -> Result<PromotionPlan> {
        let (root, rel_path) = self.fs.resolve_io(&target)?;
        let root_path = self.root().to_path_buf();
        let resolved = PromotionTarget::resolve(target_abs.clone(), &rel_path, move |rel| {
            RootedFs::ensure_path_names_root(&root_path, &root)?;
            root.open_dir(rel)
        })?;
        drafts::refuse_target_inside(scan.src(), resolved.abs(), &target)?;
        let companions = scan.inspection().has_attachments;
        if !companions && !fs_ops::is_editable_text(&target) {
            return Err(ChanError::NotEditableText(target));
        }
        let (parent_dir, leaf) = (resolved.parent_dir(), resolved.leaf());
        let parent_node = dir_node(parent_dir)?;
        let (mode, merge_into) = match parent_dir.symlink_metadata(leaf) {
            Ok(_) if !companions => return Err(ChanError::PathAlreadyExists(target)),
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                let node = dir_at(parent_dir, leaf)
                    .map_err(|error| {
                        ChanError::io_with_context(
                            error,
                            format!("failed to inspect target {target}"),
                        )
                    })?
                    .ok_or_else(PromotionPlan::changed)?;
                let into = open_dir_at(parent_dir, leaf, node)
                    .map_err(|error| {
                        ChanError::io_with_context(error, format!("failed to open target {target}"))
                    })?
                    .ok_or_else(PromotionPlan::changed)?;
                drafts::preflight_draft_merge(&scan, &into, &target)?;
                (PromotionMode::MergeFolder, Some(node))
            }
            Ok(_) => return Err(ChanError::PathAlreadyExists(target)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mode = if companions {
                    PromotionMode::NewFolder
                } else {
                    PromotionMode::File
                };
                (mode, None)
            }
            // A draft of one file leaves a look that failed to its
            // publication, which refuses a taken name.
            Err(_) if !companions => (PromotionMode::File, None),
            Err(error) => {
                return Err(ChanError::io_with_context(
                    error,
                    format!("failed to inspect target {target}"),
                ))
            }
        };
        let lifetime_id = scan
            .id()
            .ok_or_else(|| ChanError::Io("standalone drafts have no workspace lifetime ID".into()))?
            .to_string();
        let top_names = scan.top_names();
        let top_entries = top_names
            .iter()
            .map(|name| fs_ops::rel_path_text(Path::new(name)))
            .collect();
        let parent = rel_path
            .parent()
            .map(fs_ops::rel_path_text)
            .unwrap_or_default();
        Ok(PromotionPlan {
            scan,
            lifetime_id,
            requested,
            target,
            target_abs,
            parent,
            parent_node,
            mode,
            merge_into,
            top_names,
            top_entries,
            identities,
        })
    }

    /// Copy the planned draft into a private stage beside its target: a
    /// temporary file for a draft of one file, a stage folder otherwise,
    /// both under hidden names in the folder that holds the target, each
    /// file synced. The draft store's serial is not held.
    ///
    /// The folder that holds the target is opened again and must be the one
    /// the plan saw. After the copy the draft's entries are read once more
    /// and must be exactly the ones the plan saw, none added, removed,
    /// replaced or written, and the copy must hold each of them: any
    /// difference is `WriteConflict { current_mtime_ns: None }`. `cancelled`
    /// is asked before the copy and before each entry of a draft with
    /// companions, and `true` ends the call as `Cancelled`.
    /// Every failure removes the stage before it answers.
    pub fn stage_promotion(
        &self,
        plan: PromotionPlan,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StagedPromotion> {
        self.stage_planned(plan, cancelled)
            .map_err(|error| self.root_loss_or(error))
    }

    fn stage_planned(
        &self,
        plan: PromotionPlan,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StagedPromotion> {
        let target = self.open_planned_target(&plan)?;
        #[cfg(test)]
        drafts::steps::reached(drafts::steps::Step::Resolved)?;
        if cancelled() {
            return Err(ChanError::Cancelled);
        }
        // The stage's guard is made first and dropped by every early return
        // below, which removes whatever was copied.
        let (mut stage, tree) = match plan.mode {
            PromotionMode::File => {
                let parent = Box::new(target.parent_dir().try_clone()?);
                let source = plan.scan.src().join(plan.scan.primary());
                let temp = drafts::stage_file_copy(&source, parent, target.abs())?;
                (Stage::File(temp), None)
            }
            PromotionMode::NewFolder | PromotionMode::MergeFolder => {
                let (guard, tree) = drafts::stage_tree(
                    &plan.scan,
                    target.parent_dir(),
                    target.parent_abs(),
                    cancelled,
                )?;
                (Stage::Folder(guard), Some(tree))
            }
        };
        #[cfg(any(test, feature = "test-hooks"))]
        promotion_hooks::run(plan.scan.src(), promotion_hooks::Step::Staged);
        if drafts::draft_identities(&plan.scan)? != plan.identities {
            return Err(PromotionPlan::changed());
        }
        let seal = seal_stage(&plan, &target, &mut stage, tree)?;
        #[cfg(any(test, feature = "test-hooks"))]
        promotion_hooks::run(plan.scan.src(), promotion_hooks::Step::Compared);
        Ok(StagedPromotion(Box::new(Staged {
            plan,
            target,
            stage,
            seal: Some(seal),
        })))
    }

    /// Check that the draft of `staged` is still what its plan read, for a
    /// caller that waits between the stage and the publication: the draft's
    /// marker still holds the plan's lifetime (`StaleDraft` otherwise), and
    /// its entries, read now, are exactly the plan's, none added, removed,
    /// replaced or written (`WriteConflict { current_mtime_ns: None }`
    /// otherwise). On a lost root the answer is the root's loss, as every
    /// call of a promotion answers it.
    ///
    /// A look at each entry of the draft, as the stage's own comparison is,
    /// and like it under no lock: the draft store's serial is not taken, so
    /// the check never waits on another draft's create or retirement. Its
    /// answer holds only when it is given;
    /// [`retire_promoted_draft`](Self::retire_promoted_draft) compares again,
    /// under the serial, before it removes anything.
    pub fn verify_promotion_source(&self, staged: &StagedPromotion) -> Result<()> {
        self.source_unchanged(&staged.0.plan)
            .map_err(|error| self.root_loss_or(error))
    }

    fn source_unchanged(&self, plan: &PromotionPlan) -> Result<()> {
        drafts::ensure_lifetime(
            self.draft_store()?.drafts_dir(),
            plan.name(),
            &plan.lifetime_id,
        )?;
        if drafts::draft_identities(&plan.scan)? != plan.identities {
            return Err(PromotionPlan::changed());
        }
        Ok(())
    }

    /// Open the folder that holds the plan's target, through the root
    /// handle as the plan opened it. A folder that cannot be reached as the
    /// plan reached it ([`reopen_refusal`]), or that is another folder than
    /// the plan saw, is a change since the plan.
    fn open_planned_target(&self, plan: &PromotionPlan) -> Result<PromotionTarget> {
        let (root, rel_path) = self.fs.resolve_io(&plan.target)?;
        let root_path = self.root().to_path_buf();
        let opened = PromotionTarget::open(&plan.target_abs, &rel_path, move |rel| {
            RootedFs::ensure_path_names_root(&root_path, &root)?;
            root.open_dir(rel)
        })?;
        let target = opened.map_err(|error| reopen_refusal(error, &plan.target_abs))?;
        if dir_node(target.parent_dir())? != plan.parent_node {
            return Err(PromotionPlan::changed());
        }
        Ok(target)
    }

    /// Publish a staged draft at its target without replacing anything
    /// there: one placement for a file, one rename for a new folder, one
    /// placement per top-level entry for a merge.
    ///
    /// Before anything is placed, each of these is looked at once more, a
    /// constant number of looks whatever the draft holds: the draft's
    /// marker still holds the plan's lifetime (`StaleDraft` otherwise); the
    /// root's path still names the root, and the path of the folder that
    /// holds the target still reaches the folder the plan saw; the target is
    /// still absent (`PathAlreadyExists`), or a merge's target is still the
    /// folder the plan saw; and the stage is still the one that was sealed.
    /// A changed folder or stage is `WriteConflict { current_mtime_ns: None
    /// }`. Both arms make every one of these looks, on every call.
    ///
    /// With [`PublishArm::NativeOnly`], a filesystem without the rename
    /// that refuses an existing destination answers
    /// [`PromotionRefusal::NeedsShared`] with nothing placed: the placement
    /// is that rename or nothing, and the rename itself is what finds out,
    /// with no separate probe. A refusal hands the stage back and never
    /// removes it; what this call placed before a later placement failed
    /// is taken back, last placed first, each entry by what was placed in
    /// it, which for a folder a merge placed grows with that folder. On
    /// success the stage, emptied by the publication, is removed.
    pub fn publish_promotion(
        &self,
        mut staged: StagedPromotion,
        arm: PublishArm,
    ) -> std::result::Result<PublishedPromotion, PromotionRefusal> {
        let base = match self.check_staged(&mut staged.0) {
            Ok(base) => base,
            Err(error) => return Err(self.refused(error, staged)),
        };
        let placed = match self.place_staged(&mut staged.0, base.as_ref(), arm) {
            Ok(Placement::Done(placed)) => placed,
            Ok(Placement::NoNativeArm) => return Err(PromotionRefusal::NeedsShared(staged)),
            Err(error) => return Err(self.refused(error, staged)),
        };
        let Staged {
            plan,
            target,
            stage,
            seal: _,
        } = *staged.0;
        // The publication emptied the stage, so removing it costs the same
        // whatever the draft held.
        drop(stage);
        #[cfg(any(test, feature = "test-hooks"))]
        promotion_hooks::run(plan.scan.src(), promotion_hooks::Step::Published);
        Ok(PublishedPromotion {
            plan,
            target,
            base,
            placed,
        })
    }

    fn refused(&self, error: ChanError, staged: StagedPromotion) -> PromotionRefusal {
        PromotionRefusal::Failed {
            error: self.root_loss_or(error),
            staged,
        }
    }

    /// The looks a publication takes before it places anything. Answers
    /// the folder a merge places into, opened as the folder the plan saw.
    fn check_staged(&self, staged: &mut Staged) -> Result<Option<Dir>> {
        let Staged {
            plan,
            target,
            stage,
            seal,
        } = staged;
        drafts::ensure_lifetime(
            self.draft_store()?.drafts_dir(),
            plan.name(),
            &plan.lifetime_id,
        )?;
        // The reopening first looks that the root's path still names the
        // root handle, so a moved or replaced root stops here too.
        let reached = target
            .reopen()
            .map_err(|error| reopen_refusal(error, target.abs()))?;
        if dir_node(&reached)? != plan.parent_node {
            return Err(PromotionPlan::changed());
        }
        let (parent_dir, leaf) = (target.parent_dir(), target.leaf());
        let base = match plan.merge_into {
            None => {
                if parent_dir.symlink_metadata(leaf).is_ok() {
                    return Err(ChanError::PathAlreadyExists(plan.target.clone()));
                }
                None
            }
            Some(node) => Some(
                open_dir_at(parent_dir, leaf, node)
                    .map_err(|error| {
                        ChanError::io_with_context(
                            error,
                            format!("failed to open target {}", plan.target),
                        )
                    })?
                    .ok_or_else(PromotionPlan::changed)?,
            ),
        };
        if !seal_holds(parent_dir, stage, seal.as_ref())? {
            return Err(PromotionPlan::changed());
        }
        Ok(base)
    }

    /// Place the stage at the target. The seal leaves the stage for the
    /// placement and comes back only when nothing was placed for want of
    /// the native rename.
    fn place_staged(
        &self,
        staged: &mut Staged,
        base: Option<&Dir>,
        arm: PublishArm,
    ) -> Result<Placement> {
        let Staged {
            plan,
            target,
            stage,
            seal,
        } = staged;
        let native_only = arm == PublishArm::NativeOnly;
        #[cfg(all(unix, any(test, feature = "test-hooks")))]
        let _no_native = promotion_hooks::no_native(self).then(no_replace::native_off::scope);
        let (parent_dir, leaf) = (target.parent_dir(), Path::new(target.leaf()));
        match (stage, seal.take()) {
            (Stage::File(temp), Some(StageSeal::File(file))) => {
                match temp.publish_new_sealed(target.leaf(), file, native_only) {
                    Ok(SealedPublication::Placed(placed)) => Ok(Placement::Done(vec![placed])),
                    Ok(SealedPublication::NoNativeArm(_)) => {
                        *seal = Some(StageSeal::File(file));
                        Ok(Placement::NoNativeArm)
                    }
                    Err(error) => Err(drafts::install_error(error, leaf, &plan.target)),
                }
            }
            (
                Stage::Folder(guard),
                Some(StageSeal::Folder {
                    stage: stage_node,
                    tree: tree_node,
                    entries: FolderSeal::Whole(whole),
                }),
            ) => {
                let from = Path::new(guard.name()).join(drafts::STAGED_TREE);
                match no_replace::publish_sealed(
                    parent_dir,
                    &from,
                    whole,
                    parent_dir,
                    leaf,
                    native_only,
                ) {
                    Ok(SealedPublication::Placed(placed)) => Ok(Placement::Done(vec![placed])),
                    Ok(SealedPublication::NoNativeArm(whole)) => {
                        *seal = Some(StageSeal::Folder {
                            stage: stage_node,
                            tree: tree_node,
                            entries: FolderSeal::Whole(whole),
                        });
                        Ok(Placement::NoNativeArm)
                    }
                    Err(error) => Err(drafts::install_error(error, leaf, &plan.target)),
                }
            }
            (
                Stage::Folder(guard),
                Some(StageSeal::Folder {
                    stage: stage_node,
                    tree: tree_node,
                    entries: FolderSeal::Entries(entries),
                }),
            ) => {
                let Some(into) = base else {
                    return Err(PromotionPlan::changed());
                };
                let from = Path::new(guard.name()).join(drafts::STAGED_TREE);
                match place_entries(parent_dir, &from, entries, into, &plan.target, native_only)? {
                    Ok(placed) => Ok(Placement::Done(placed)),
                    Err(entries) => {
                        *seal = Some(StageSeal::Folder {
                            stage: stage_node,
                            tree: tree_node,
                            entries: FolderSeal::Entries(entries),
                        });
                        Ok(Placement::NoNativeArm)
                    }
                }
            }
            // A stage whose seal an earlier publication spent, or one that
            // does not fit its stage.
            _ => Err(PromotionPlan::changed()),
        }
    }

    /// Make a published draft final: everything placed is checked to be
    /// where it was placed and its folders are synced, the folder published
    /// into is synced, a merge's target must still have its name,
    /// everything placed is looked at once more, and the path of the folder
    /// that holds the target must still reach the folder the promotion
    /// worked in. A failure of any of these takes back everything the
    /// publication placed and keeps the draft: `WriteConflict {
    /// current_mtime_ns: None }` for an entry or a folder another writer
    /// moved, replaced or changed, the sync's own error otherwise.
    pub fn settle_promotion(&self, published: PublishedPromotion) -> Result<SettledPromotion> {
        let PublishedPromotion {
            plan,
            target,
            base,
            placed,
        } = published;
        drafts::settle_published(
            &plan.target,
            &target,
            base.as_ref(),
            placed,
            plan.merge_into,
        )
        .map_err(|error| self.root_loss_or(error))?;
        #[cfg(any(test, feature = "test-hooks"))]
        promotion_hooks::run(plan.scan.src(), promotion_hooks::Step::Settled);
        Ok(SettledPromotion { plan })
    }

    /// Retire the draft of a settled promotion, under the draft store's
    /// serial, held for this alone. The draft's marker is read once more
    /// first: a draft that is gone or is another lifetime than the plan's,
    /// discarded and its name reused since the publication, is
    /// `StaleDraft`, with the target published and whatever has the name
    /// left as it is. Then the draft's entries are compared with the plan's
    /// where it is: changed since the plan read it, or not readable whole,
    /// it stays at its name, nothing of it moved, and the answer is
    /// [`PromotionRetirement::KeptChanged`] with that name and the lifetime
    /// left live. Otherwise the draft goes into the store's staging by one
    /// rename, which a writer that works by the draft's path cannot follow;
    /// a rename that fails is `DraftBroken`, with the target published and
    /// the draft where it was.
    ///
    /// In staging the draft's entries are compared with the plan's again,
    /// for a change that raced the rename. Equal, the draft is removed
    /// there, a copy that cannot be removed left for a later open's sweep,
    /// and the answer is [`PromotionRetirement::Retired`]: the draft's
    /// lifetime is retired in this Workspace too, whether or not the caller
    /// holds its lifecycle, so a try for it is stale from then on. Changed,
    /// or not readable whole, the draft is never removed: it gets a name in
    /// the drafts directory back, its own, or where something took that name
    /// meanwhile a new one beside it, by a move that replaces nothing, and
    /// the answer is [`PromotionRetirement::KeptChanged`] with that name and
    /// the lifetime left live. A draft no move places stays in the store's
    /// staging, renamed there, where the rename succeeds, to a name no sweep
    /// removes, and the answer is `DraftBroken` naming where it is. The
    /// target stays published whatever the answer.
    pub fn retire_promoted_draft(&self, settled: SettledPromotion) -> Result<PromotionRetirement> {
        let SettledPromotion { plan } = settled;
        let retired = self
            .draft_store()?
            .retire_promoted(
                &plan.scan,
                &plan.lifetime_id,
                &plan.identities,
                &plan.target,
            )
            .map_err(|error| self.root_loss_or(error))?;
        if matches!(retired, Retirement::Removed) {
            self.draft_operations
                .observe_absent(plan.name(), &plan.lifetime_id);
        }
        let primary_path = match plan.mode {
            PromotionMode::File => plan.target.clone(),
            PromotionMode::NewFolder | PromotionMode::MergeFolder => format!(
                "{}/{}",
                plan.target,
                fs_ops::rel_path_text(plan.scan.primary())
            ),
        };
        let report = DraftPromoteReport {
            name: plan.scan.inspection().name.clone(),
            target_path: plan.target,
            primary_path,
            mode: plan.mode.reported(),
        };
        Ok(match retired {
            Retirement::Removed => PromotionRetirement::Retired(report),
            Retirement::Kept(kept_name) => PromotionRetirement::KeptChanged { report, kept_name },
        })
    }

    /// Remove the stage of a promotion that is not going to be published,
    /// which costs as much as the stage holds. A stage folder whose name is
    /// still in the folder that holds the target afterwards is an error; a
    /// stage file that could not be removed is named in a warning.
    pub fn discard_promotion(&self, staged: StagedPromotion) -> Result<()> {
        let Staged { target, stage, .. } = *staged.0;
        let name = match &stage {
            Stage::File(_) => None,
            Stage::Folder(guard) => Some(guard.name().to_string()),
        };
        drop(stage);
        match name {
            Some(name) if target.parent_dir().symlink_metadata(&name).is_ok() => {
                Err(ChanError::Io(format!(
                    "failed to remove the promotion stage {name} in {}",
                    target.parent_abs().display()
                )))
            }
            _ => Ok(()),
        }
    }

    /// The root's loss when the root is lost, as a write answers it, else
    /// `error`.
    fn root_loss_or(&self, error: ChanError) -> ChanError {
        match self.ensure_root_available() {
            Err(lost) => lost,
            Ok(()) => error,
        }
    }
}

/// The answer for a folder that holds a planned target and could not be
/// opened again through the root handle, the target at `target_abs`. A
/// folder that is gone, a name that is no longer a folder, a root that
/// moved, a path that now leaves the root and a path that now goes through
/// a loop of links are all a change since the plan, `WriteConflict {
/// current_mtime_ns: None }`. Any other failure of the open is its own
/// error, never a conflict.
fn reopen_refusal(error: std::io::Error, target_abs: &Path) -> ChanError {
    if matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    ) || no_replace::was_moved(&error)
        || loops_through_links(&error)
    {
        return PromotionPlan::changed();
    }
    let parent_abs = target_abs.parent().unwrap_or(target_abs);
    let message = format!(
        "failed to open target parent {}: {error}",
        parent_abs.display()
    );
    match fs_ops::map_cap_err(error, parent_abs) {
        ChanError::SymlinkEscape(_) => PromotionPlan::changed(),
        _ => ChanError::Io(message),
    }
}

/// Whether an open through the root handle gave up on a path that goes
/// through a loop of links: `ELOOP` on Unix, from the kernel or from
/// `cap_std`'s own count of links followed, which on Windows answers
/// `ERROR_TOO_MANY_LINKS`. Read by its number: the pinned toolchain's
/// error kind for a loop is unstable.
fn loops_through_links(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
    }
    #[cfg(windows)]
    {
        error.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_TOO_MANY_LINKS as i32)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = error;
        false
    }
}

/// Seal a finished stage: check that a stage folder holds a copy of each
/// entry the plan saw and nothing else, and read what the publication and
/// its last checks compare. `tree` is the staged tree's handle for a stage folder, closed
/// here: a held handle below the stage would refuse its publication where
/// an open directory cannot be moved.
fn seal_stage(
    plan: &PromotionPlan,
    target: &PromotionTarget,
    stage: &mut Stage,
    tree: Option<Dir>,
) -> Result<StageSeal> {
    match (stage, tree) {
        (Stage::File(temp), _) => Ok(StageSeal::File(
            temp.seal()?.ok_or_else(PromotionPlan::changed)?,
        )),
        (Stage::Folder(guard), Some(tree)) => {
            let staged = drafts::tree_identities(&tree, false)?;
            let copied = staged.len() == plan.identities.len()
                && staged.iter().zip(&plan.identities).all(
                    |((rel, staged), (planned_rel, planned))| {
                        rel == planned_rel && staged.same_shape(planned)
                    },
                );
            if !copied {
                return Err(PromotionPlan::changed());
            }
            let parent_dir = target.parent_dir();
            let stage_name = OsStr::new(guard.name());
            let stage_node = dir_at(parent_dir, stage_name)?.ok_or_else(PromotionPlan::changed)?;
            let stage_dir = open_dir_at(parent_dir, stage_name, stage_node)?
                .ok_or_else(PromotionPlan::changed)?;
            let tree_name = OsStr::new(drafts::STAGED_TREE);
            let tree_node = dir_at(&stage_dir, tree_name)?.ok_or_else(PromotionPlan::changed)?;
            let entries = match plan.mode {
                PromotionMode::MergeFolder => FolderSeal::Entries(
                    plan.top_names
                        .iter()
                        .map(|name| Ok((name.clone(), no_replace::seal(&tree, name)?)))
                        .collect::<std::io::Result<_>>()?,
                ),
                PromotionMode::File | PromotionMode::NewFolder => {
                    FolderSeal::Whole(no_replace::seal(&stage_dir, tree_name)?)
                }
            };
            Ok(StageSeal::Folder {
                stage: stage_node,
                tree: tree_node,
                entries,
            })
        }
        (Stage::Folder(_), None) => Err(PromotionPlan::changed()),
    }
}

/// Whether the stage in `parent_dir` is still what `seal` read: a stage
/// file with every mark as it was, or a stage folder and its tree at their
/// names. A stage with no seal, spent by a failed publication, never is.
fn seal_holds(
    parent_dir: &Dir,
    stage: &mut Stage,
    seal: Option<&StageSeal>,
) -> std::io::Result<bool> {
    match (stage, seal) {
        (Stage::File(temp), Some(StageSeal::File(sealed))) => Ok(temp.seal()? == Some(*sealed)),
        (Stage::Folder(guard), Some(StageSeal::Folder { stage, tree, .. })) => {
            let Some(stage_dir) = open_dir_at(parent_dir, OsStr::new(guard.name()), *stage)? else {
                return Ok(false);
            };
            match dir_at(&stage_dir, OsStr::new(drafts::STAGED_TREE)) {
                Ok(now) => Ok(now == Some(*tree)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error),
            }
        }
        _ => Ok(false),
    }
}

/// Publish each sealed top-level entry of the staged tree `from`, relative
/// to `parent_dir`, into the existing folder `into` at `target_rel`, in
/// order, none over an entry that has its name. A failure takes back the
/// entries already placed, last first, each by what was placed and never as
/// a subtree. The inner `Err` is the first entry finding the native rename
/// unavailable under `native_only`: nothing was placed and every seal comes
/// back.
fn place_entries(
    parent_dir: &Dir,
    from: &Path,
    entries: SealedEntries,
    into: &Dir,
    target_rel: &str,
    native_only: bool,
) -> Result<std::result::Result<Vec<Placed>, SealedEntries>> {
    let mut placed = Vec::new();
    let mut entries = entries.into_iter();
    let refused = loop {
        let Some((name, seal)) = entries.next() else {
            return Ok(Ok(placed));
        };
        let child_rel = format!("{target_rel}/{}", name.to_string_lossy());
        // An early refusal; the publication is what refuses a late entry.
        if into.symlink_metadata(&name).is_ok() {
            break ChanError::PathAlreadyExists(child_rel);
        }
        let to = Path::new(&name);
        match no_replace::publish_sealed(parent_dir, &from.join(to), seal, into, to, native_only) {
            Ok(SealedPublication::Placed(child)) => placed.push(child),
            Ok(SealedPublication::NoNativeArm(seal)) if placed.is_empty() => {
                return Ok(Err(std::iter::once((name, seal)).chain(entries).collect()));
            }
            // The entries placed before this one are taken back by
            // removing them, so the stage no longer holds the whole draft
            // and cannot be published another way.
            Ok(SealedPublication::NoNativeArm(_)) => {
                break ChanError::Io(format!(
                    "the rename that refuses an existing destination stopped being available \
                     while {target_rel} was published"
                ));
            }
            Err(error) => break drafts::install_error(error, to, &child_rel),
        }
    };
    for child in placed.into_iter().rev() {
        child.withdraw(into);
    }
    Err(refused)
}

/// Steps inside the promotion facade for a test that pauses a promotion or
/// kills the process at one, and a seam for a filesystem without the native
/// rename.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`. A hook is keyed by the draft's directory, the
/// workspace's drafts directory ([`Workspace::drafts_dir`]) joined with the
/// draft's name, and the step, runs once, on the thread of the call that
/// reaches the step, and the guard [`at`] returns removes a hook no
/// promotion ran. A hook may block or end the process.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod promotion_hooks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    #[cfg(unix)]
    use super::Workspace;

    /// Where in a promotion a hook runs.
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub enum Step {
        /// In [`Workspace::plan_promotion`](super::Workspace::plan_promotion),
        /// with the plan made and the draft store's serial released, before
        /// the call answers.
        Planned,
        /// In [`Workspace::stage_promotion`](super::Workspace::stage_promotion),
        /// with every entry copied and synced, before the draft's entries
        /// are compared with the plan.
        Staged,
        /// In [`Workspace::stage_promotion`](super::Workspace::stage_promotion),
        /// with the draft compared and the stage sealed, before the call
        /// answers.
        Compared,
        /// In [`Workspace::publish_promotion`](super::Workspace::publish_promotion),
        /// with everything placed and the emptied stage removed, before the
        /// call answers.
        Published,
        /// In [`Workspace::settle_promotion`](super::Workspace::settle_promotion),
        /// with the publication synced and confirmed, before the call
        /// answers.
        Settled,
    }

    type Key = (PathBuf, Step);
    type Hook = Box<dyn FnOnce() + Send>;
    static HOOKS: LazyLock<Mutex<HashMap<Key, Hook>>> = LazyLock::new(Default::default);

    /// Removes its hook if no promotion ran it.
    pub struct HookGuard(Key);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            HOOKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `hook` once when a promotion of the draft whose directory is
    /// `draft` reaches `step`.
    pub fn at(draft: &Path, step: Step, hook: impl FnOnce() + Send + 'static) -> HookGuard {
        let key = (draft.to_path_buf(), step);
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), Box::new(hook));
        HookGuard(key)
    }

    pub(super) fn run(draft: &Path, step: Step) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(draft.to_path_buf(), step));
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(unix)]
    static NO_NATIVE: LazyLock<Mutex<std::collections::HashSet<PathBuf>>> =
        LazyLock::new(Default::default);

    /// Ends [`force_no_native`] when dropped.
    #[cfg(unix)]
    pub struct Guard(PathBuf);

    #[cfg(unix)]
    impl Drop for Guard {
        fn drop(&mut self) {
            NO_NATIVE
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Make every placement of a promotion in `workspace` find the native
    /// rename unavailable, as on a filesystem without it, until the guard
    /// drops: a native-only publication places nothing, and one that may
    /// fall back takes the fallback. Unix only, the one family with a
    /// fallback to take.
    #[cfg(unix)]
    pub fn force_no_native(workspace: &Workspace) -> Guard {
        let drafts = workspace.drafts_dir().to_path_buf();
        NO_NATIVE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(drafts.clone());
        Guard(drafts)
    }

    #[cfg(unix)]
    pub(super) fn no_native(workspace: &Workspace) -> bool {
        NO_NATIVE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(workspace.drafts_dir())
    }
}

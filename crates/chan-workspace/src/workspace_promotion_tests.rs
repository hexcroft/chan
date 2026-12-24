use super::*;
use crate::library::Library;
use crate::no_replace::hooks::{self as publish_hooks, Arm, Point};
use cap_std::fs::Dir;
use promotion_hooks::Step;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;
use tempfile::TempDir;

/// A workspace with its startup recovery stopped, so nothing but the test
/// touches its tree or its draft store, and a `notes/` folder in its root.
struct Fixture {
    workspace: Arc<Workspace>,
    _library: Library,
    _root: TempDir,
    _config: TempDir,
}

/// The names a draft with companions holds, and the bytes of each file.
const COMPANIONS: [(&str, &[u8]); 3] = [
    ("draft.md", b"mine"),
    ("image.png", &[1, 2, 3]),
    ("sub/deep.txt", b"deep"),
];

impl Fixture {
    fn new() -> Self {
        let config = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let library = Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.stop_open_recovery();
        std::fs::create_dir(workspace.root().join("notes")).unwrap();
        Self {
            workspace,
            _library: library,
            _root: root,
            _config: config,
        }
    }

    fn ws(&self) -> &Workspace {
        &self.workspace
    }

    fn abs(&self, rel: &str) -> PathBuf {
        self.workspace.root().join(rel)
    }

    /// The directory of the draft `untitled`.
    fn draft(&self) -> PathBuf {
        self.workspace.drafts_dir().join("untitled")
    }

    /// The draft `untitled` holding one file, `draft.md`. Answers its
    /// lifetime ID.
    fn note(&self) -> String {
        self.ws()
            .create_draft("untitled", "draft.md", "mine")
            .unwrap()
    }

    /// The draft `untitled` holding [`COMPANIONS`]. Answers its lifetime ID.
    fn note_with_companions(&self) -> String {
        let id = self.note();
        seed_companions(&self.draft());
        id
    }

    /// The draft `untitled` planned and staged for `target`.
    fn staged(&self, id: &str, target: &str) -> StagedPromotion {
        let plan = self.ws().plan_promotion("untitled", id, target).unwrap();
        self.ws().stage_promotion(plan, &|| false).unwrap()
    }
}

fn seed_companions(draft: &Path) {
    std::fs::create_dir(draft.join("sub")).unwrap();
    for (rel, bytes) in &COMPANIONS[1..] {
        std::fs::write(draft.join(rel), bytes).unwrap();
    }
}

/// Every file under `dir` with its bytes, and every folder as an entry with
/// no bytes, keyed by its path below `dir`; empty when `dir` is absent.
fn below(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    if !dir.exists() {
        return out;
    }
    for entry in walkdir::WalkDir::new(dir).min_depth(1) {
        let entry = entry.unwrap();
        let rel = fs_ops::rel_path_text(entry.path().strip_prefix(dir).unwrap());
        let bytes = if entry.file_type().is_file() {
            std::fs::read(entry.path()).unwrap()
        } else {
            b"/".to_vec()
        };
        out.insert(rel, bytes);
    }
    out
}

/// What a draft holding [`COMPANIONS`] is once published as a folder.
fn companions_published() -> BTreeMap<String, Vec<u8>> {
    let mut out: BTreeMap<String, Vec<u8>> = COMPANIONS
        .iter()
        .map(|(rel, bytes)| (rel.to_string(), bytes.to_vec()))
        .collect();
    out.insert("sub".into(), b"/".to_vec());
    out
}

/// The stage names in `dir`: every entry under the writer's hidden prefix,
/// read with `std::fs::read_dir`, which hides nothing.
fn stages(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".chan-write-"))
        .collect();
    names.sort();
    names
}

fn is_drift(error: &ChanError) -> bool {
    matches!(
        error,
        ChanError::WriteConflict {
            current_mtime_ns: None
        }
    )
}

type Publication = std::result::Result<PublishedPromotion, PromotionRefusal>;

/// The error and the stage of a publication that was refused.
fn refused(publication: Publication) -> (ChanError, StagedPromotion) {
    assert!(
        matches!(publication, Err(PromotionRefusal::Failed { .. })),
        "the publication was not refused: {publication:?}"
    );
    match publication {
        Err(PromotionRefusal::Failed { error, staged }) => (error, staged),
        _ => unreachable!("matched above"),
    }
}

/// The stage of a native-only publication that placed nothing.
#[cfg(unix)]
fn needs_shared(publication: Publication) -> StagedPromotion {
    assert!(
        matches!(publication, Err(PromotionRefusal::NeedsShared(_))),
        "the publication did not ask for the fallback: {publication:?}"
    );
    match publication {
        Err(PromotionRefusal::NeedsShared(staged)) => staged,
        _ => unreachable!("matched above"),
    }
}

/// Settle and retire a publication, answering its report.
#[cfg(unix)]
fn finish(f: &Fixture, published: PublishedPromotion) -> drafts::DraftPromoteReport {
    let settled = f.ws().settle_promotion(published).unwrap();
    f.ws().retire_promoted_draft(settled).unwrap()
}

/// Whether the tests run as root, which no permission bit stops.
#[cfg(unix)]
fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Give the folder `path` the permission bits `mode`.
#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Another valid lifetime ID than any the store mints here.
fn other_id() -> String {
    format!("v1:{}", "0".repeat(64))
}

fn write_marker(draft: &Path, id: &str) {
    std::fs::write(draft.join(".chan-draft-id"), format!("{id}\n")).unwrap();
}

// ---- the plan

#[test]
fn a_single_file_draft_plans_as_a_file_at_the_chosen_path() {
    let f = Fixture::new();
    let id = f.note();

    let plan = f
        .ws()
        .plan_promotion("untitled", &id, "notes/report.md")
        .unwrap();

    assert_eq!(plan.mode(), PromotionMode::File);
    assert_eq!(plan.name(), "untitled");
    assert_eq!(plan.lifetime_id(), id);
    assert_eq!(plan.requested_path(), "notes/report.md");
    assert_eq!(plan.target_path(), "notes/report.md");
    assert_eq!(plan.parent_path(), "notes");
    assert_eq!(plan.stem_path(), None);
    assert_eq!(plan.top_entries(), ["draft.md"]);
    assert_eq!((plan.entry_count(), plan.total_size()), (1, 4));
    // A plan is a look: nothing is staged and nothing is published.
    assert!(stages(&f.abs("notes")).is_empty());
    assert_eq!(below(&f.abs("notes")), BTreeMap::new());
    assert_eq!(std::fs::read(f.draft().join("draft.md")).unwrap(), b"mine");
}

#[test]
fn a_draft_with_companions_plans_as_a_new_folder_named_after_the_stem() {
    let f = Fixture::new();
    let id = f.note_with_companions();

    let plan = f.ws().plan_promotion("untitled", &id, "report.md").unwrap();

    assert_eq!(plan.mode(), PromotionMode::NewFolder);
    assert_eq!(plan.requested_path(), "report.md");
    assert_eq!(plan.target_path(), "report");
    assert_eq!(plan.stem_path(), Some("report"));
    // The root is the folder that holds the target.
    assert_eq!(plan.parent_path(), "");
    assert_eq!(plan.top_entries(), ["draft.md", "image.png", "sub"]);
    assert_eq!((plan.entry_count(), plan.total_size()), (4, 11));
    assert!(!f.abs("report").exists() && !f.abs("report.md").exists());
}

#[test]
fn a_draft_with_companions_plans_as_a_merge_into_a_stem_that_is_a_folder() {
    let f = Fixture::new();
    let id = f.note_with_companions();
    std::fs::create_dir(f.abs("notes/report")).unwrap();
    std::fs::write(f.abs("notes/report/other.md"), "theirs").unwrap();

    let plan = f
        .ws()
        .plan_promotion("untitled", &id, "notes/report.md")
        .unwrap();

    assert_eq!(plan.mode(), PromotionMode::MergeFolder);
    assert_eq!(plan.requested_path(), "notes/report.md");
    assert_eq!(plan.target_path(), "notes/report");
    assert_eq!(plan.stem_path(), Some("notes/report"));
    assert_eq!(plan.parent_path(), "notes");
    assert_eq!(plan.top_entries(), ["draft.md", "image.png", "sub"]);
    assert_eq!(
        below(&f.abs("notes/report")),
        BTreeMap::from([("other.md".to_string(), b"theirs".to_vec())])
    );
}

#[test]
fn a_plan_refuses_a_stem_that_is_not_a_folder_and_an_entry_already_in_the_stem() {
    let f = Fixture::new();
    let id = f.note_with_companions();
    std::fs::write(f.abs("notes/taken"), "a file").unwrap();
    std::fs::create_dir(f.abs("notes/report")).unwrap();
    std::fs::write(f.abs("notes/report/image.png"), "theirs").unwrap();

    let not_a_folder = f.ws().plan_promotion("untitled", &id, "notes/taken.md");
    let entry_taken = f.ws().plan_promotion("untitled", &id, "notes/report.md");

    assert!(
        matches!(&not_a_folder, Err(ChanError::PathAlreadyExists(path)) if path == "notes/taken"),
        "{not_a_folder:?}"
    );
    assert!(
        matches!(
            &entry_taken,
            Err(ChanError::PathAlreadyExists(path)) if path == "notes/report/image.png"
        ),
        "{entry_taken:?}"
    );
    assert_eq!(std::fs::read(f.abs("notes/taken")).unwrap(), b"a file");
    assert_eq!(
        below(&f.abs("notes/report")),
        BTreeMap::from([("image.png".to_string(), b"theirs".to_vec())])
    );
    assert!(stages(&f.abs("notes")).is_empty());
    assert_eq!(below(&f.draft()).len(), 5);
}

#[test]
fn a_plan_for_another_lifetime_a_missing_marker_or_a_missing_draft_is_stale() {
    let f = Fixture::new();
    let id = f.note();
    let is_stale = |result: Result<PromotionPlan>| matches!(&result, Err(ChanError::StaleDraft { name }) if name == "untitled");

    let another = f
        .ws()
        .plan_promotion("untitled", &other_id(), "notes/report.md");
    assert!(is_stale(another), "another lifetime was planned");

    std::fs::remove_file(f.draft().join(".chan-draft-id")).unwrap();
    let no_marker = f.ws().plan_promotion("untitled", &id, "notes/report.md");
    assert!(is_stale(no_marker), "a draft with no marker was planned");

    std::fs::remove_dir_all(f.draft()).unwrap();
    let no_draft = f.ws().plan_promotion("untitled", &id, "notes/report.md");
    assert!(is_stale(no_draft), "a missing draft was planned");

    assert_eq!(below(&f.abs("notes")), BTreeMap::new());
}

#[test]
fn a_draft_that_changed_since_its_scan_has_no_identities_to_plan_from() {
    let f = Fixture::new();
    f.note_with_companions();
    let scan = drafts::scan_workspace_draft(f.ws().drafts_dir(), "untitled").unwrap();
    assert_eq!(drafts::draft_identities(&scan).unwrap().len(), 4);

    std::fs::write(f.draft().join("late.png"), [9]).unwrap();
    let added = drafts::draft_identities(&scan);

    assert!(matches!(&added, Err(error) if is_drift(error)), "{added:?}");
}

/// The plan keeps no handle of the folder that holds the target; the stage
/// does, since everything it publishes goes through that handle.
#[cfg(target_os = "linux")]
#[test]
fn a_plan_holds_no_handle_of_the_targets_folder_and_a_stage_holds_one() {
    let f = Fixture::new();
    let id = f.note();
    let notes = f.abs("notes").canonicalize().unwrap();
    let handles = || {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
            .filter(|open| *open == notes)
            .count()
    };
    assert_eq!(handles(), 0);

    let plan = f
        .ws()
        .plan_promotion("untitled", &id, "notes/report.md")
        .unwrap();
    assert_eq!(handles(), 0, "the plan holds the target's folder open");

    let staged = f.ws().stage_promotion(plan, &|| false).unwrap();
    assert!(handles() > 0, "the stage does not hold the target's folder");
    drop(staged);
    assert_eq!(handles(), 0);
}

#[test]
fn every_promotion_type_can_be_sent_to_and_shared_with_another_thread() {
    fn sendable<T: Send + Sync + 'static>() {}
    sendable::<PromotionMode>();
    sendable::<PromotionPlan>();
    sendable::<StagedPromotion>();
    sendable::<PublishedPromotion>();
    sendable::<SettledPromotion>();
    sendable::<PublishArm>();
    sendable::<PromotionRefusal>();
}

// ---- the calls in order

#[test]
fn the_calls_in_order_publish_each_mode_and_retire_the_draft() {
    for (mode, target) in [
        (PromotionMode::File, "notes/report.md"),
        (PromotionMode::NewFolder, "notes/report"),
        (PromotionMode::MergeFolder, "notes/report"),
    ] {
        let f = Fixture::new();
        let id = match mode {
            PromotionMode::File => f.note(),
            _ => f.note_with_companions(),
        };
        if mode == PromotionMode::MergeFolder {
            std::fs::create_dir(f.abs("notes/report")).unwrap();
            std::fs::write(f.abs("notes/report/other.md"), "theirs").unwrap();
        }

        let staged = f.staged(&id, "notes/report.md");
        assert_eq!(staged.plan().mode(), mode);
        assert_eq!(stages(&f.abs("notes")).len(), 1, "{mode:?}: one stage");
        let published = f
            .ws()
            .publish_promotion(staged, PublishArm::NativeOnly)
            .unwrap();
        assert_eq!(
            (published.target_path(), published.mode()),
            (target, mode),
            "{mode:?}"
        );
        assert_eq!(published.plan().requested_path(), "notes/report.md");
        assert!(stages(&f.abs("notes")).is_empty(), "{mode:?}: stage left");
        assert!(f.draft().is_dir(), "{mode:?}: retired before its settle");
        let settled = f.ws().settle_promotion(published).unwrap();
        assert_eq!((settled.target_path(), settled.mode()), (target, mode));
        assert_eq!(settled.plan().name(), "untitled");
        let report = f.ws().retire_promoted_draft(settled).unwrap();

        let primary = match mode {
            PromotionMode::File => "notes/report.md",
            _ => "notes/report/draft.md",
        };
        assert_eq!(
            report,
            drafts::DraftPromoteReport {
                name: "untitled".into(),
                target_path: target.into(),
                primary_path: primary.into(),
                mode: reported(mode),
            },
            "{mode:?}"
        );
        assert!(!f.draft().exists(), "{mode:?}: the draft stayed");
        let mut expected = match mode {
            PromotionMode::File => BTreeMap::from([("report.md".to_string(), b"mine".to_vec())]),
            _ => companions_published()
                .into_iter()
                .map(|(rel, bytes)| (format!("report/{rel}"), bytes))
                .chain([("report".to_string(), b"/".to_vec())])
                .collect(),
        };
        if mode == PromotionMode::MergeFolder {
            expected.insert("report/other.md".into(), b"theirs".to_vec());
        }
        assert_eq!(below(&f.abs("notes")), expected, "{mode:?}");
    }
}

/// The mode a report names for a promotion in `mode`.
fn reported(mode: PromotionMode) -> drafts::DraftPromoteMode {
    match mode {
        PromotionMode::File => drafts::DraftPromoteMode::File,
        PromotionMode::NewFolder => drafts::DraftPromoteMode::DirectoryCreated,
        PromotionMode::MergeFolder => drafts::DraftPromoteMode::DirectoryMerged,
    }
}

/// A promotion is paused between its copy and its compare, and a discard
/// of another draft, which takes the draft store's serial, runs to its end
/// meanwhile.
#[test]
fn the_draft_stores_serial_is_free_between_a_promotions_copy_and_its_compare() {
    let f = Fixture::new();
    f.note_with_companions();
    f.ws().create_draft("other", "draft.md", "theirs").unwrap();
    let (reached_tx, reached) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let _pause = promotion_hooks::at(&f.draft(), Step::Staged, move || {
        let _ = reached_tx.send(());
        let _ = released.recv_timeout(Duration::from_secs(60));
    });
    let promoter = std::thread::spawn({
        let workspace = Arc::clone(&f.workspace);
        move || workspace.promote_draft("untitled", "notes/report.md")
    });
    reached
        .recv_timeout(Duration::from_secs(60))
        .expect("the promotion reaches its staged step");

    let (discarder, done) = discard_other(&f);
    let discarded = done.recv_timeout(Duration::from_secs(5));
    release.send(()).unwrap();
    let report = promoter.join().unwrap();
    discarder.join().unwrap();

    assert!(
        matches!(discarded, Ok(Ok(()))),
        "a discard waited for a promotion that had copied its draft: {discarded:?}"
    );
    assert_eq!(report.unwrap().target_path, "notes/report");
    assert_eq!(below(&f.abs("notes/report")), companions_published());
    assert!(!f.draft().exists());
    assert!(!f.ws().drafts_dir().join("other").exists());
}

/// Discard the draft `other` of `f` on a thread of its own, which reports
/// the answer when the discard returns.
fn discard_other(f: &Fixture) -> (std::thread::JoinHandle<()>, mpsc::Receiver<Result<()>>) {
    let (done_tx, done) = mpsc::channel();
    let workspace = Arc::clone(&f.workspace);
    let discarder = std::thread::spawn(move || {
        let _ = done_tx.send(workspace.discard_draft("other"));
    });
    (discarder, done)
}

/// A stage is held inside its copy, at the question it asks before the
/// first entry, and a discard of another draft runs to its end meanwhile.
#[test]
fn the_draft_stores_serial_is_free_while_a_stage_copies_its_draft() {
    let f = Fixture::new();
    let id = f.note_with_companions();
    f.ws().create_draft("other", "draft.md", "theirs").unwrap();
    let plan = f
        .ws()
        .plan_promotion("untitled", &id, "notes/report.md")
        .unwrap();
    let (reached_tx, reached) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let stager = std::thread::spawn({
        let workspace = Arc::clone(&f.workspace);
        move || {
            let asked = Cell::new(0);
            // The second question is the copy's first.
            let mid_copy = || {
                if asked.replace(asked.get() + 1) == 1 {
                    let _ = reached_tx.send(());
                    let _ = released.recv_timeout(Duration::from_secs(60));
                }
                false
            };
            workspace.stage_promotion(plan, &mid_copy)
        }
    });
    reached
        .recv_timeout(Duration::from_secs(60))
        .expect("the stage asks inside its copy");

    let (discarder, done) = discard_other(&f);
    let discarded = done.recv_timeout(Duration::from_secs(5));
    release.send(()).unwrap();
    let staged = stager.join().unwrap();
    discarder.join().unwrap();

    assert!(
        matches!(discarded, Ok(Ok(()))),
        "a discard waited for a stage that was copying: {discarded:?}"
    );
    let staged = staged.unwrap();
    assert_eq!(stages(&f.abs("notes")).len(), 1);
    drop(staged);
    assert_eq!(below(&f.abs("notes")), BTreeMap::new());
    assert!(!f.ws().drafts_dir().join("other").exists());
}

/// A retirement is held where it is about to remove the retired draft, and
/// a discard of another draft waits until the retirement ends.
#[test]
fn the_draft_stores_serial_is_held_while_a_promoted_draft_is_retired() {
    let f = Fixture::new();
    let id = f.note();
    f.ws().create_draft("other", "draft.md", "theirs").unwrap();
    let staged = f.staged(&id, "notes/report.md");
    let published = f
        .ws()
        .publish_promotion(staged, PublishArm::NativeOnly)
        .unwrap();
    let settled = f.ws().settle_promotion(published).unwrap();
    let (reached_tx, reached) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    crate::draft_hold::on_step(
        f.ws().drafts_dir(),
        crate::draft_hold::SOURCE_REMOVING,
        move |_| {
            let _ = reached_tx.send(());
            let _ = released.recv_timeout(Duration::from_secs(60));
            Ok(())
        },
    );
    let retirer = std::thread::spawn({
        let workspace = Arc::clone(&f.workspace);
        move || workspace.retire_promoted_draft(settled)
    });
    reached
        .recv_timeout(Duration::from_secs(60))
        .expect("the retirement reaches its removal");

    let (discarder, done) = discard_other(&f);
    let meanwhile = done.recv_timeout(Duration::from_millis(500));
    release.send(()).unwrap();
    let report = retirer.join().unwrap();
    let after = done.recv_timeout(Duration::from_secs(60));
    discarder.join().unwrap();

    assert!(
        meanwhile.is_err(),
        "a discard ran while a retirement held the store: {meanwhile:?}"
    );
    assert!(matches!(after, Ok(Ok(()))), "{after:?}");
    assert_eq!(report.unwrap().target_path, "notes/report.md");
    assert!(!f.draft().exists());
    assert!(!f.ws().drafts_dir().join("other").exists());
}

// ---- the stage

#[test]
fn a_draft_changed_between_its_plan_and_its_compare_is_a_conflict_and_leaves_no_stage() {
    type Change = fn(&Path);
    let rewritten: Change = |draft| std::fs::write(draft.join("image.png"), [7; 9]).unwrap();
    let replaced: Change = |draft| {
        // The same bytes in another file.
        std::fs::write(draft.join("fresh"), "mine").unwrap();
        std::fs::rename(draft.join("fresh"), draft.join("draft.md")).unwrap();
    };
    let added: Change = |draft| std::fs::write(draft.join("late.png"), [9]).unwrap();
    let removed: Change = |draft| std::fs::remove_file(draft.join("sub/deep.txt")).unwrap();
    for (case, companions, change) in [
        ("rewritten", true, rewritten),
        ("replaced", true, replaced),
        ("replaced, one file", false, replaced),
        ("added", true, added),
        ("removed", true, removed),
    ] {
        let f = Fixture::new();
        let id = if companions {
            f.note_with_companions()
        } else {
            f.note()
        };
        let plan = f
            .ws()
            .plan_promotion("untitled", &id, "notes/report.md")
            .unwrap();
        let draft = f.draft();
        let _change = promotion_hooks::at(&f.draft(), Step::Staged, move || change(&draft));

        let staged = f.ws().stage_promotion(plan, &|| false);

        assert!(
            matches!(&staged, Err(error) if is_drift(error)),
            "{case}: {staged:?}"
        );
        assert_eq!(below(&f.abs("notes")), BTreeMap::new(), "{case}");
        assert!(f.draft().join("draft.md").is_file(), "{case}: draft gone");
    }
}

/// A folder of the draft is moved out before the copy lists it and moved
/// back before the compare: every entry of the draft is the one the plan
/// saw, and the copy lacks the folder.
#[test]
fn a_folder_out_of_the_draft_during_the_copy_and_back_before_the_compare_is_a_conflict() {
    let f = Fixture::new();
    let id = f.note_with_companions();
    let plan = f
        .ws()
        .plan_promotion("untitled", &id, "notes/report.md")
        .unwrap();
    let (inside, aside) = (
        f.draft().join("sub"),
        f.ws().drafts_dir().with_file_name("aside"),
    );
    let _back = promotion_hooks::at(&f.draft(), Step::Staged, {
        let (inside, aside) = (inside.clone(), aside.clone());
        move || std::fs::rename(aside, inside).unwrap()
    });
    let asked = Cell::new(0);
    // The first question comes before the copy reads the draft.
    let move_out = || {
        if asked.replace(asked.get() + 1) == 0 {
            std::fs::rename(&inside, &aside).unwrap();
        }
        false
    };

    let staged = f.ws().stage_promotion(plan, &move_out);

    assert!(
        matches!(&staged, Err(error) if is_drift(error)),
        "{staged:?}"
    );
    assert_eq!(below(&f.abs("notes")), BTreeMap::new());
    assert_eq!(std::fs::read(inside.join("deep.txt")).unwrap(), b"deep");
}

#[test]
fn a_targets_folder_replaced_after_the_plan_is_a_conflict_and_nothing_is_staged() {
    let f = Fixture::new();
    let id = f.note_with_companions();
    let plan = f
        .ws()
        .plan_promotion("untitled", &id, "notes/report.md")
        .unwrap();
    std::fs::rename(f.abs("notes"), f.abs("notes-old")).unwrap();
    std::fs::create_dir(f.abs("notes")).unwrap();

    let staged = f.ws().stage_promotion(plan, &|| false);

    assert!(
        matches!(&staged, Err(error) if is_drift(error)),
        "{staged:?}"
    );
    assert_eq!(below(&f.abs("notes")), BTreeMap::new());
    assert_eq!(below(&f.abs("notes-old")), BTreeMap::new());
    assert_eq!(below(&f.draft()).len(), 5);
}

/// A stage asked to stop at its `at`-th question, counted from 0, and at no
/// other: before anything is copied (0), or between two entries of a draft
/// with companions (2). The copy asks once before each entry it copies and
/// never for the marker it skips, so question 1 comes before the first
/// entry and question 2 after it, whatever order the draft lists in. Either
/// way the copy is not finished.
#[test]
fn a_cancelled_stage_answers_cancelled_and_leaves_no_stage() {
    for (case, companions, at) in [
        ("before the copy, one file", false, 0),
        ("before the copy", true, 0),
        ("between entries", true, 2),
    ] {
        let f = Fixture::new();
        let id = if companions {
            f.note_with_companions()
        } else {
            f.note()
        };
        let plan = f
            .ws()
            .plan_promotion("untitled", &id, "notes/report.md")
            .unwrap();
        let (copied_tx, copied) = mpsc::channel();
        let _copied = promotion_hooks::at(&f.draft(), Step::Staged, move || {
            let _ = copied_tx.send(());
        });
        let notes = f.abs("notes");
        let asked = Cell::new(0);
        let staged_then = Cell::new(0);
        let cancelled = || {
            let stop = asked.replace(asked.get() + 1) == at;
            if stop {
                // What the stage holds when it is told to stop.
                let entries = stages(&notes)
                    .iter()
                    .map(|stage| below(&notes.join(stage).join("draft")).len())
                    .sum();
                staged_then.set(entries);
            }
            stop
        };

        let staged = f.ws().stage_promotion(plan, &cancelled);

        assert!(
            matches!(staged, Err(ChanError::Cancelled)),
            "{case}: {staged:?}"
        );
        assert!(
            copied.try_recv().is_err(),
            "{case}: the copy ran to its end"
        );
        assert_eq!(
            staged_then.get() > 0,
            at > 0,
            "{case}: {} entries were staged when the stage was told to stop",
            staged_then.get()
        );
        assert_eq!(below(&f.abs("notes")), BTreeMap::new(), "{case}");
        assert!(f.draft().join("draft.md").is_file(), "{case}: draft gone");
    }
}

/// `notes/` is renamed and a symbolic link to a directory outside the root
/// takes its name between the plan and the stage. The path of the target's
/// folder now leaves the root: a change since the plan, and nothing is
/// staged on either side of the link.
#[cfg(unix)]
#[test]
fn a_targets_folder_behind_a_link_out_of_the_root_since_the_plan_is_a_conflict() {
    let f = Fixture::new();
    let id = f.note_with_companions();
    std::fs::create_dir(f.abs("notes/sub")).unwrap();
    let outside = TempDir::new().unwrap();
    std::fs::create_dir(outside.path().join("sub")).unwrap();
    let plan = f
        .ws()
        .plan_promotion("untitled", &id, "notes/sub/report.md")
        .unwrap();
    std::fs::rename(f.abs("notes"), f.abs("notes-old")).unwrap();
    std::os::unix::fs::symlink(outside.path(), f.abs("notes")).unwrap();

    let staged = f.ws().stage_promotion(plan, &|| false);

    assert!(
        matches!(&staged, Err(error) if is_drift(error)),
        "{staged:?}"
    );
    let only_sub = BTreeMap::from([("sub".to_string(), b"/".to_vec())]);
    assert_eq!(below(outside.path()), only_sub);
    assert_eq!(below(&f.abs("notes-old")), only_sub);
    assert_eq!(below(&f.draft()).len(), 5);
}

/// The target's folder is there and is the one the plan saw, and this
/// process may not open it: the open's own error, at the stage and at the
/// publication, and never the conflict a changed folder answers.
#[cfg(unix)]
#[test]
fn a_targets_folder_that_cannot_be_opened_is_its_own_error_and_never_a_conflict() {
    if is_root() {
        return;
    }
    let unopened = |error: &ChanError| matches!(error, ChanError::Io(message) if message.starts_with("failed to open target parent"));

    let f = Fixture::new();
    let id = f.note();
    let plan = f
        .ws()
        .plan_promotion("untitled", &id, "notes/report.md")
        .unwrap();
    set_mode(&f.abs("notes"), 0o000);
    let staged = f.ws().stage_promotion(plan, &|| false);
    set_mode(&f.abs("notes"), 0o755);
    assert!(
        matches!(&staged, Err(error) if unopened(error)),
        "{staged:?}"
    );
    assert_eq!(below(&f.abs("notes")), BTreeMap::new());

    let staged = f.staged(&id, "notes/report.md");
    set_mode(&f.abs("notes"), 0o000);
    let publication = f.ws().publish_promotion(staged, PublishArm::NativeOnly);
    set_mode(&f.abs("notes"), 0o755);
    let (error, staged) = refused(publication);
    assert!(unopened(&error), "{error:?}");
    assert_eq!(stages(&f.abs("notes")).len(), 1);
    drop(staged);
    assert_eq!(below(&f.abs("notes")), BTreeMap::new());
    assert_eq!(std::fs::read(f.draft().join("draft.md")).unwrap(), b"mine");
}

#[test]
fn a_discarded_stage_is_removed_and_its_draft_stays() {
    for companions in [false, true] {
        let f = Fixture::new();
        let id = if companions {
            f.note_with_companions()
        } else {
            f.note()
        };
        let staged = f.staged(&id, "notes/report.md");
        assert_eq!(stages(&f.abs("notes")).len(), 1);

        f.ws().discard_promotion(staged).unwrap();

        assert_eq!(below(&f.abs("notes")), BTreeMap::new());
        assert!(f.draft().join("draft.md").is_file());
    }
}

// ---- the publication's looks

/// What another writer does between the stage and the publication, and the
/// refusal it must meet. Each case runs under both arms: the looks are the
/// same whichever arm is asked.
struct Recheck {
    case: &'static str,
    mode: PromotionMode,
    interfere: fn(&Fixture),
    refusal: fn(&ChanError) -> bool,
}

fn stale(error: &ChanError) -> bool {
    matches!(error, ChanError::StaleDraft { name } if name == "untitled")
}

/// Stage a draft in `mode`, let the case's writer act, publish, and check
/// the refusal and that the stage is still on disk until it is dropped or
/// discarded. Answers the fixture for what the case checks further.
fn recheck(case: &Recheck, arm: PublishArm, discard: bool) -> Fixture {
    recheck_watched(case, arm, discard, || ())
}

/// [`recheck`], with `watch` run right before the publication, where a test
/// sets what it watches the publication with.
fn recheck_watched(
    case: &Recheck,
    arm: PublishArm,
    discard: bool,
    watch: impl FnOnce(),
) -> Fixture {
    let Recheck {
        case,
        mode,
        interfere,
        refusal,
    } = case;
    let label = format!("{case}, {arm:?}");
    let f = Fixture::new();
    let id = match mode {
        PromotionMode::File => f.note(),
        _ => f.note_with_companions(),
    };
    if *mode == PromotionMode::MergeFolder {
        std::fs::create_dir(f.abs("notes/report")).unwrap();
    }
    let staged = f.staged(&id, "notes/report.md");
    assert_eq!(staged.plan().mode(), *mode, "{label}");
    interfere(&f);
    watch();

    let (error, staged) = refused(f.ws().publish_promotion(staged, arm));

    assert!(refusal(&error), "{label}: {error:?}");
    assert_eq!(stages_on_disk(&f), 1, "{label}: the stage is gone");
    if discard {
        f.ws().discard_promotion(staged).unwrap();
    } else {
        drop(staged);
    }
    assert_eq!(stages_on_disk(&f), 0, "{label}: the stage stayed");
    f
}

/// How many stages there are in the folder `notes` of `f`, wherever a case
/// left it: at its own path, renamed beside it, or in a root moved away.
fn stages_on_disk(f: &Fixture) -> usize {
    [
        f.abs("notes"),
        f.abs("notes-old"),
        moved_root(f).join("notes"),
    ]
    .iter()
    .filter(|folder| folder.is_dir())
    .map(|folder| stages(folder).len())
    .sum()
}

/// Where a case moves the workspace root of `f` to.
fn moved_root(f: &Fixture) -> PathBuf {
    f.workspace.root().with_extension("moved")
}

const ARMS: [PublishArm; 2] = [PublishArm::NativeOnly, PublishArm::AllowFallback];

#[test]
fn a_publication_refuses_a_marker_that_holds_another_lifetime() {
    let case = Recheck {
        case: "marker changed",
        mode: PromotionMode::NewFolder,
        interfere: |f| write_marker(&f.draft(), &other_id()),
        refusal: stale,
    };
    for arm in ARMS {
        let f = recheck(&case, arm, false);
        assert_eq!(below(&f.abs("notes")), BTreeMap::new());
        assert_eq!(below(&f.draft()).len(), 5);
    }
}

#[test]
fn a_publication_refuses_a_draft_whose_marker_is_gone() {
    let case = Recheck {
        case: "marker gone",
        mode: PromotionMode::File,
        interfere: |f| std::fs::remove_file(f.draft().join(".chan-draft-id")).unwrap(),
        refusal: stale,
    };
    for arm in ARMS {
        let f = recheck(&case, arm, true);
        assert_eq!(below(&f.abs("notes")), BTreeMap::new());
        assert_eq!(std::fs::read(f.draft().join("draft.md")).unwrap(), b"mine");
    }
}

#[test]
fn a_publication_refuses_a_targets_folder_replaced_since_the_plan() {
    let case = Recheck {
        case: "parent replaced",
        mode: PromotionMode::NewFolder,
        interfere: |f| {
            std::fs::rename(f.abs("notes"), f.abs("notes-old")).unwrap();
            std::fs::create_dir(f.abs("notes")).unwrap();
        },
        refusal: is_drift,
    };
    for arm in ARMS {
        let f = recheck(&case, arm, false);
        assert_eq!(below(&f.abs("notes")), BTreeMap::new());
        assert_eq!(below(&f.abs("notes-old")), BTreeMap::new());
        assert_eq!(below(&f.draft()).len(), 5);
    }
}

/// The root is renamed away and nothing takes its path. The answer is the
/// root's loss, as every write answers it, and nothing is placed in the
/// moved tree.
#[cfg(unix)]
#[test]
fn a_publication_refuses_a_root_that_moved() {
    let case = Recheck {
        case: "root moved",
        mode: PromotionMode::NewFolder,
        interfere: |f| std::fs::rename(f.workspace.root(), moved_root(f)).unwrap(),
        refusal: |error| matches!(error, ChanError::WorkspaceRootMissing(_)),
    };
    for arm in ARMS {
        let f = recheck(&case, arm, false);
        assert_eq!(below(&moved_root(&f).join("notes")), BTreeMap::new());
        assert_eq!(below(&f.draft()).len(), 5);
        std::fs::remove_dir_all(moved_root(&f)).unwrap();
    }
}

/// A name taken since the plan is refused by the publication's own look,
/// before the stage is offered to a rename at all.
#[test]
fn a_publication_refuses_a_target_taken_since_the_plan_before_it_places_anything() {
    for mode in [PromotionMode::File, PromotionMode::NewFolder] {
        let case = Recheck {
            case: "target taken",
            mode,
            interfere: |f| {
                let taken = match f.draft().join("sub").exists() {
                    true => "notes/report",
                    false => "notes/report.md",
                };
                std::fs::write(f.abs(taken), "theirs").unwrap();
            },
            refusal: |error| {
                matches!(
                    error,
                    ChanError::PathAlreadyExists(path)
                        if path == "notes/report" || path == "notes/report.md"
                )
            },
        };
        for arm in ARMS {
            let _hooks = publish_hooks::force(Arm::Native);
            let tried = Rc::new(Cell::new(false));

            let f = recheck_watched(&case, arm, false, || {
                let tried = Rc::clone(&tried);
                publish_hooks::at(Point::Publish, move || {
                    tried.set(true);
                    Ok(())
                });
            });

            assert!(
                !tried.get(),
                "{mode:?}, {arm:?}: a taken target was still offered to a rename"
            );
            let taken = match mode {
                PromotionMode::File => "report.md",
                _ => "report",
            };
            assert_eq!(
                below(&f.abs("notes")),
                BTreeMap::from([(taken.to_string(), b"theirs".to_vec())]),
                "{mode:?}, {arm:?}"
            );
            assert!(f.draft().join("draft.md").is_file());
        }
    }
}

#[test]
fn a_publication_refuses_a_merge_target_replaced_since_the_plan() {
    let case = Recheck {
        case: "merge target replaced",
        mode: PromotionMode::MergeFolder,
        interfere: |f| {
            std::fs::rename(f.abs("notes/report"), f.abs("notes/report-old")).unwrap();
            std::fs::create_dir(f.abs("notes/report")).unwrap();
        },
        refusal: is_drift,
    };
    for arm in ARMS {
        let f = recheck(&case, arm, false);
        assert_eq!(
            below(&f.abs("notes")),
            BTreeMap::from([
                ("report".to_string(), b"/".to_vec()),
                ("report-old".to_string(), b"/".to_vec()),
            ])
        );
        assert_eq!(below(&f.draft()).len(), 5);
    }
}

#[test]
fn a_publication_refuses_a_stage_whose_tree_or_file_is_not_the_sealed_one() {
    let cases = [
        Recheck {
            case: "staged tree replaced",
            mode: PromotionMode::NewFolder,
            interfere: |f| {
                let stage = stages(&f.abs("notes")).pop().expect("a stage");
                let stage = f.abs("notes").join(stage);
                std::fs::rename(stage.join("draft"), stage.join("sealed")).unwrap();
                std::fs::create_dir(stage.join("draft")).unwrap();
            },
            refusal: is_drift,
        },
        Recheck {
            case: "staged file written",
            mode: PromotionMode::File,
            interfere: |f| {
                let stage = stages(&f.abs("notes")).pop().expect("a stage");
                std::fs::write(f.abs("notes").join(stage), "another writer's bytes").unwrap();
            },
            refusal: is_drift,
        },
    ];
    for case in &cases {
        for arm in ARMS {
            let f = recheck(case, arm, false);
            assert_eq!(below(&f.abs("notes")), BTreeMap::new(), "{}", case.case);
            assert!(f.draft().join("draft.md").is_file());
        }
    }
}

/// A merge places its entries in name order. The second finds its name
/// taken since the plan: it is refused before it is offered to a rename,
/// and the first, already placed, is taken back.
#[test]
fn a_merge_whose_second_entry_is_refused_takes_back_the_first() {
    for arm in ARMS {
        let f = Fixture::new();
        let id = f.note_with_companions();
        std::fs::create_dir(f.abs("notes/report")).unwrap();
        std::fs::write(f.abs("notes/report/other.md"), "theirs").unwrap();
        let staged = f.staged(&id, "notes/report.md");
        std::fs::write(f.abs("notes/report/image.png"), "late").unwrap();
        let _hooks = publish_hooks::force(Arm::Native);
        let offered = Rc::new(Cell::new(0));
        for _ in 0..3 {
            let offered = Rc::clone(&offered);
            publish_hooks::at(Point::Publish, move || {
                offered.set(offered.get() + 1);
                Ok(())
            });
        }

        let (error, staged) = refused(f.ws().publish_promotion(staged, arm));

        assert!(
            matches!(&error, ChanError::PathAlreadyExists(path) if path == "notes/report/image.png"),
            "{arm:?}: {error:?}"
        );
        assert_eq!(
            below(&f.abs("notes/report")),
            BTreeMap::from([
                ("image.png".to_string(), b"late".to_vec()),
                ("other.md".to_string(), b"theirs".to_vec()),
            ]),
            "{arm:?}: the first entry was not taken back"
        );
        assert_eq!(
            offered.get(),
            1,
            "{arm:?}: the taken entry was offered to a rename"
        );
        assert_eq!(stages(&f.abs("notes")).len(), 1, "{arm:?}");

        // The stage lost the entry that was placed and taken back, so it is
        // published no further, also once the name is free again.
        std::fs::remove_file(f.abs("notes/report/image.png")).unwrap();
        let (again, staged) = refused(f.ws().publish_promotion(staged, arm));
        assert!(is_drift(&again), "{arm:?}: {again:?}");
        assert_eq!(
            below(&f.abs("notes/report")),
            BTreeMap::from([("other.md".to_string(), b"theirs".to_vec())]),
            "{arm:?}"
        );
        drop(staged);
        assert!(stages(&f.abs("notes")).is_empty(), "{arm:?}");
        assert_eq!(below(&f.draft()).len(), 5, "{arm:?}");
    }
}

/// The publication itself refuses a sealed file that changed after its
/// seal, whatever looked at the stage before: nothing takes the name.
#[test]
fn a_sealed_file_written_after_its_seal_is_not_published() {
    let folder = TempDir::new().unwrap();
    let dir = Dir::open_ambient_dir(folder.path(), cap_std::ambient_authority()).unwrap();
    std::fs::write(folder.path().join("stage"), "sealed").unwrap();
    let seal = crate::no_replace::seal(&dir, std::ffi::OsStr::new("stage")).unwrap();
    std::fs::write(folder.path().join("stage"), "written since").unwrap();

    let published = crate::no_replace::publish_sealed(
        &dir,
        Path::new("stage"),
        seal,
        &dir,
        Path::new("note.md"),
        false,
    );

    assert!(
        matches!(&published, Err(error) if error.kind() == std::io::ErrorKind::InvalidData),
        "{published:?}"
    );
    assert_eq!(
        below(folder.path()),
        BTreeMap::from([("stage".to_string(), b"written since".to_vec())])
    );
}

// ---- without the native rename

/// A native-only publication on a filesystem without the native rename
/// places nothing and hands its stage back; the same stage then publishes
/// by the fallback.
#[cfg(unix)]
#[test]
fn without_the_native_rename_a_native_only_publication_places_nothing_and_the_fallback_publishes() {
    for mode in [
        PromotionMode::File,
        PromotionMode::NewFolder,
        PromotionMode::MergeFolder,
    ] {
        let f = Fixture::new();
        let id = match mode {
            PromotionMode::File => f.note(),
            _ => f.note_with_companions(),
        };
        if mode == PromotionMode::MergeFolder {
            std::fs::create_dir(f.abs("notes/report")).unwrap();
        }
        let before: BTreeMap<String, Vec<u8>> = below(&f.abs("notes"))
            .into_iter()
            .filter(|(rel, _)| !rel.starts_with(".chan-write-"))
            .collect();
        let staged = f.staged(&id, "notes/report.md");
        let _no_native = promotion_hooks::force_no_native(f.ws());

        let staged = needs_shared(f.ws().publish_promotion(staged, PublishArm::NativeOnly));

        let visible = |f: &Fixture| -> BTreeMap<String, Vec<u8>> {
            below(&f.abs("notes"))
                .into_iter()
                .filter(|(rel, _)| !rel.starts_with(".chan-write-"))
                .collect()
        };
        assert_eq!(visible(&f), before, "{mode:?}: something was placed");
        assert_eq!(stages(&f.abs("notes")).len(), 1, "{mode:?}: stage gone");

        let published = f
            .ws()
            .publish_promotion(staged, PublishArm::AllowFallback)
            .unwrap();
        let report = finish(&f, published);

        assert_eq!(report.mode, reported(mode), "{mode:?}");
        let expected = match mode {
            PromotionMode::File => BTreeMap::from([("report.md".to_string(), b"mine".to_vec())]),
            _ => companions_published()
                .into_iter()
                .map(|(rel, bytes)| (format!("report/{rel}"), bytes))
                .chain([("report".to_string(), b"/".to_vec())])
                .collect(),
        };
        assert_eq!(below(&f.abs("notes")), expected, "{mode:?}");
        assert!(!f.draft().exists(), "{mode:?}: the draft stayed");
    }
}

/// The one-call promotion allows the fallback: on a filesystem without the
/// native rename it publishes each mode all the same.
#[cfg(unix)]
#[test]
fn without_the_native_rename_the_one_call_promotion_publishes_by_the_fallback() {
    for mode in [
        PromotionMode::File,
        PromotionMode::NewFolder,
        PromotionMode::MergeFolder,
    ] {
        let f = Fixture::new();
        match mode {
            PromotionMode::File => f.note(),
            _ => f.note_with_companions(),
        };
        if mode == PromotionMode::MergeFolder {
            std::fs::create_dir(f.abs("notes/report")).unwrap();
        }
        let _no_native = promotion_hooks::force_no_native(f.ws());

        let report = f.ws().promote_draft("untitled", "notes/report.md");

        let (target, primary) = match mode {
            PromotionMode::File => ("notes/report.md", "notes/report.md"),
            _ => ("notes/report", "notes/report/draft.md"),
        };
        assert_eq!(
            report.as_ref().ok(),
            Some(&drafts::DraftPromoteReport {
                name: "untitled".into(),
                target_path: target.into(),
                primary_path: primary.into(),
                mode: reported(mode),
            }),
            "{mode:?}: {report:?}"
        );
        let expected = match mode {
            PromotionMode::File => BTreeMap::from([("report.md".to_string(), b"mine".to_vec())]),
            _ => companions_published()
                .into_iter()
                .map(|(rel, bytes)| (format!("report/{rel}"), bytes))
                .chain([("report".to_string(), b"/".to_vec())])
                .collect(),
        };
        assert_eq!(below(&f.abs("notes")), expected, "{mode:?}");
        assert!(!f.draft().exists(), "{mode:?}: the draft stayed");
    }
}

/// The call that may fall back looks at everything the first call looked
/// at: a marker changed between the two calls is another lifetime.
#[cfg(unix)]
#[test]
fn a_marker_changed_between_the_native_only_call_and_the_fallback_call_is_stale() {
    let f = Fixture::new();
    let id = f.note_with_companions();
    let staged = f.staged(&id, "notes/report.md");
    let _no_native = promotion_hooks::force_no_native(f.ws());
    let staged = needs_shared(f.ws().publish_promotion(staged, PublishArm::NativeOnly));
    write_marker(&f.draft(), &other_id());

    let (error, staged) = refused(f.ws().publish_promotion(staged, PublishArm::AllowFallback));

    assert!(stale(&error), "{error:?}");
    assert_eq!(stages(&f.abs("notes")).len(), 1);
    drop(staged);
    assert_eq!(below(&f.abs("notes")), BTreeMap::new());
    assert_eq!(below(&f.draft()).len(), 5);
}

/// The native rename places a merge's first entry and is unavailable for
/// the second. The first is taken back by removing it, so the stage no
/// longer holds the whole draft: the answer is a refusal, never the request
/// for a fallback that would publish what is left.
#[cfg(unix)]
#[test]
fn a_native_rename_lost_after_a_merge_placed_an_entry_is_refused_and_takes_the_entry_back() {
    let f = Fixture::new();
    let id = f.note_with_companions();
    std::fs::create_dir(f.abs("notes/report")).unwrap();
    let staged = f.staged(&id, "notes/report.md");
    let _hooks = publish_hooks::force(Arm::Native);
    publish_hooks::at(Point::Publish, || Ok(()));
    // From the second entry on, as on a filesystem without the native call.
    publish_hooks::at(Point::Publish, || {
        std::mem::forget(publish_hooks::force(Arm::Link));
        Ok(())
    });

    let (error, staged) = refused(f.ws().publish_promotion(staged, PublishArm::NativeOnly));

    assert!(
        matches!(&error, ChanError::Io(message) if message.contains("stopped being available")),
        "{error:?}"
    );
    assert_eq!(below(&f.abs("notes/report")), BTreeMap::new());
    assert_eq!(stages(&f.abs("notes")).len(), 1);
    drop(staged);
    assert!(stages(&f.abs("notes")).is_empty());
    assert_eq!(below(&f.draft()).len(), 5);
}

// ---- the settle and the retirement

#[test]
fn a_settle_that_cannot_sync_takes_the_publication_back_and_keeps_the_draft() {
    for companions in [false, true] {
        let f = Fixture::new();
        let id = if companions {
            f.note_with_companions()
        } else {
            f.note()
        };
        let staged = f.staged(&id, "notes/report.md");
        let published = f
            .ws()
            .publish_promotion(staged, PublishArm::NativeOnly)
            .unwrap();
        assert!(!below(&f.abs("notes")).is_empty());
        let _hooks = publish_hooks::force(Arm::Native);
        publish_hooks::at(Point::Promoted, || {
            Err(std::io::Error::other("injected sync failure"))
        });

        let settled = f.ws().settle_promotion(published);

        let target = if companions {
            "notes/report"
        } else {
            "notes/report.md"
        };
        assert!(
            matches!(
                &settled,
                Err(ChanError::Io(message))
                    if message.starts_with(&format!("failed to make {target} durable"))
            ),
            "{settled:?}"
        );
        assert_eq!(below(&f.abs("notes")), BTreeMap::new());
        assert!(f.draft().join("draft.md").is_file());
    }
}

#[test]
fn a_settle_that_finds_its_publication_moved_is_a_conflict_and_keeps_the_draft() {
    let f = Fixture::new();
    let id = f.note_with_companions();
    let staged = f.staged(&id, "notes/report.md");
    let published = f
        .ws()
        .publish_promotion(staged, PublishArm::NativeOnly)
        .unwrap();
    std::fs::rename(f.abs("notes/report"), f.abs("notes/elsewhere")).unwrap();

    let settled = f.ws().settle_promotion(published);

    assert!(
        matches!(&settled, Err(error) if is_drift(error)),
        "{settled:?}"
    );
    // What was placed is taken back from the folder another writer moved,
    // which itself stays where it was moved.
    assert_eq!(
        below(&f.abs("notes")),
        BTreeMap::from([("elsewhere".to_string(), b"/".to_vec())])
    );
    assert_eq!(below(&f.draft()).len(), 5);
}

/// The draft's rename into the store's staging fails after the publication
/// is final: the answer is the broken draft, the target is published and
/// the draft is where it was.
#[test]
fn a_retirement_whose_staging_is_unusable_reports_the_draft_broken_with_the_target_published() {
    let f = Fixture::new();
    let id = f.note_with_companions();
    let staged = f.staged(&id, "notes/report.md");
    let published = f
        .ws()
        .publish_promotion(staged, PublishArm::NativeOnly)
        .unwrap();
    let settled = f.ws().settle_promotion(published).unwrap();
    let staging = f.ws().drafts_dir().with_file_name("drafts-staging");
    let _ = std::fs::remove_dir(&staging);
    std::fs::write(&staging, "not a folder").unwrap();

    let retired = f.ws().retire_promoted_draft(settled);

    assert!(
        matches!(
            &retired,
            Err(ChanError::DraftBroken { name, message })
                if name == "untitled"
                    && message.starts_with("saved to notes/report but failed to remove draft")
        ),
        "{retired:?}"
    );
    assert_eq!(below(&f.abs("notes/report")), companions_published());
    assert_eq!(below(&f.draft()).len(), 5);
}

/// The drafts directory refuses the rename that takes the draft out of it.
#[cfg(unix)]
#[test]
fn a_retirement_whose_rename_fails_reports_the_draft_broken_with_the_target_published() {
    if is_root() {
        return;
    }
    let f = Fixture::new();
    let id = f.note();
    let staged = f.staged(&id, "notes/report.md");
    let published = f
        .ws()
        .publish_promotion(staged, PublishArm::NativeOnly)
        .unwrap();
    let settled = f.ws().settle_promotion(published).unwrap();
    set_mode(f.ws().drafts_dir(), 0o555);

    let retired = f.ws().retire_promoted_draft(settled);

    set_mode(f.ws().drafts_dir(), 0o755);
    assert!(
        matches!(
            &retired,
            Err(ChanError::DraftBroken { name, message })
                if name == "untitled"
                    && message.starts_with("saved to notes/report.md but failed to remove draft")
        ),
        "{retired:?}"
    );
    assert_eq!(
        below(&f.abs("notes")),
        BTreeMap::from([("report.md".to_string(), b"mine".to_vec())])
    );
    assert_eq!(std::fs::read(f.draft().join("draft.md")).unwrap(), b"mine");
}

/// The promoted draft is discarded and another draft takes its name
/// between the settle and the retirement. The retirement removes only the
/// lifetime it planned with: the new draft stays whole, the answer is the
/// stale lifetime, and the target stays published.
#[test]
fn a_retirement_leaves_a_draft_of_another_lifetime_that_took_the_name_and_answers_stale() {
    let f = Fixture::new();
    let id = f.note();
    let staged = f.staged(&id, "notes/report.md");
    let published = f
        .ws()
        .publish_promotion(staged, PublishArm::NativeOnly)
        .unwrap();
    let settled = f.ws().settle_promotion(published).unwrap();
    f.ws().discard_draft("untitled").unwrap();
    let newer = f
        .ws()
        .create_draft("untitled", "draft.md", "newer")
        .unwrap();
    assert_ne!(newer, id);

    let retired = f.ws().retire_promoted_draft(settled);

    assert!(
        matches!(&retired, Err(error) if stale(error)),
        "{retired:?}"
    );
    assert_eq!(
        below(&f.draft()),
        BTreeMap::from([
            (
                ".chan-draft-id".to_string(),
                format!("{newer}\n").into_bytes()
            ),
            ("draft.md".to_string(), b"newer".to_vec()),
        ])
    );
    assert_eq!(f.ws().draft_id("untitled").unwrap(), newer);
    assert_eq!(
        below(&f.abs("notes")),
        BTreeMap::from([("report.md".to_string(), b"mine".to_vec())])
    );
}

// ---- a process that dies at a step

#[cfg(unix)]
const KILL_CONFIG: &str = "CHAN_TEST_PROMOTION_KILL_CONFIG";
#[cfg(unix)]
const KILL_ROOT: &str = "CHAN_TEST_PROMOTION_KILL_ROOT";

/// What a killed promotion left: the tree below `notes/` with every stage
/// name spelled `<stage>`, read before the workspace is opened again, and
/// that workspace.
#[cfg(unix)]
struct Killed {
    notes: BTreeMap<String, Vec<u8>>,
    workspace: Arc<Workspace>,
    _library: Library,
    _root: TempDir,
    _config: TempDir,
}

/// Run the test `name` again in a child process, which promotes a draft
/// with companions to `notes/report.md` and aborts at `step`; then read
/// what it left. In the child, the promotion itself, which never returns.
#[cfg(unix)]
fn killed_at(name: &str, step: Step) -> Killed {
    use std::os::unix::process::ExitStatusExt as _;

    if let Some(config) = std::env::var_os(KILL_CONFIG) {
        let root = PathBuf::from(std::env::var_os(KILL_ROOT).unwrap());
        let library = Library::open_at(PathBuf::from(config)).unwrap();
        let workspace = library.open_workspace(&root).unwrap();
        workspace.stop_open_recovery();
        let draft = workspace.drafts_dir().join("untitled");
        let _kill = promotion_hooks::at(&draft, step, || std::process::abort());
        let _ = workspace.promote_draft("untitled", "notes/report.md");
        panic!("the promotion ran past its kill at {step:?}");
    }

    let config = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let config_path = config.path().join("config.toml");
    {
        let library = Library::open_at(config_path.clone()).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.stop_open_recovery();
        std::fs::create_dir(workspace.root().join("notes")).unwrap();
        workspace
            .create_draft("untitled", "draft.md", "mine")
            .unwrap();
        seed_companions(&workspace.drafts_dir().join("untitled"));
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(KILL_CONFIG, &config_path)
        .env(KILL_ROOT, root.path())
        .output()
        .unwrap();
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGABRT),
        "the child did not die by abort ({:?}):\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let notes = below(&root.path().join("notes"))
        .into_iter()
        .map(|(rel, bytes)| {
            let (top, rest) = rel.split_once('/').unwrap_or((&rel, ""));
            let rel = match top.starts_with(".chan-write-") {
                true if rest.is_empty() => "<stage>".to_string(),
                true => format!("<stage>/{rest}"),
                false => rel.clone(),
            };
            (rel, bytes)
        })
        .collect();
    let library = Library::open_at(config_path).unwrap();
    let workspace = library.open_workspace(root.path()).unwrap();
    workspace.stop_open_recovery();
    Killed {
        notes,
        workspace,
        _library: library,
        _root: root,
        _config: config,
    }
}

/// The draft of a killed promotion is whole in the store.
#[cfg(unix)]
fn assert_draft_whole(killed: &Killed) {
    let mut whole = companions_published();
    let draft = killed.workspace.drafts_dir().join("untitled");
    let marker = std::fs::read(draft.join(".chan-draft-id")).unwrap();
    whole.insert(".chan-draft-id".into(), marker);
    assert_eq!(below(&draft), whole);
    assert_eq!(
        killed
            .workspace
            .inspect_draft("untitled")
            .unwrap()
            .file_count,
        3
    );
}

/// A stage folder holding the whole copy of the draft, and nothing else.
#[cfg(unix)]
fn a_whole_stage() -> BTreeMap<String, Vec<u8>> {
    companions_published()
        .into_iter()
        .map(|(rel, bytes)| (format!("<stage>/draft/{rel}"), bytes))
        .chain([
            ("<stage>".to_string(), b"/".to_vec()),
            ("<stage>/draft".to_string(), b"/".to_vec()),
        ])
        .collect()
}

/// The draft published as `notes/report`, and nothing else.
#[cfg(unix)]
fn a_whole_publication() -> BTreeMap<String, Vec<u8>> {
    companions_published()
        .into_iter()
        .map(|(rel, bytes)| (format!("report/{rel}"), bytes))
        .chain([("report".to_string(), b"/".to_vec())])
        .collect()
}

#[cfg(unix)]
#[test]
fn a_kill_after_the_plan_leaves_nothing_beside_the_target_and_the_draft_whole() {
    let killed = killed_at(
        "workspace::promotion_tests::a_kill_after_the_plan_leaves_nothing_beside_the_target_and_the_draft_whole",
        Step::Planned,
    );
    assert_eq!(killed.notes, BTreeMap::new());
    assert_draft_whole(&killed);
}

#[cfg(unix)]
#[test]
fn a_kill_after_the_copy_leaves_one_hidden_stage_and_the_draft_whole() {
    let killed = killed_at(
        "workspace::promotion_tests::a_kill_after_the_copy_leaves_one_hidden_stage_and_the_draft_whole",
        Step::Staged,
    );
    assert_eq!(killed.notes, a_whole_stage());
    assert_draft_whole(&killed);
}

#[cfg(unix)]
#[test]
fn a_kill_after_the_compare_leaves_one_hidden_stage_and_the_draft_whole() {
    let killed = killed_at(
        "workspace::promotion_tests::a_kill_after_the_compare_leaves_one_hidden_stage_and_the_draft_whole",
        Step::Compared,
    );
    assert_eq!(killed.notes, a_whole_stage());
    assert_draft_whole(&killed);
}

#[cfg(unix)]
#[test]
fn a_kill_after_the_publication_leaves_the_target_no_stage_and_the_draft_whole() {
    let killed = killed_at(
        "workspace::promotion_tests::a_kill_after_the_publication_leaves_the_target_no_stage_and_the_draft_whole",
        Step::Published,
    );
    assert_eq!(killed.notes, a_whole_publication());
    assert_draft_whole(&killed);
}

/// The draft outlives a kill between the settle and the retirement, beside
/// its published copy, and promoting it again refuses the entries the copy
/// already holds.
#[cfg(unix)]
#[test]
fn a_kill_after_the_settle_leaves_the_target_and_the_draft_whole() {
    let killed = killed_at(
        "workspace::promotion_tests::a_kill_after_the_settle_leaves_the_target_and_the_draft_whole",
        Step::Settled,
    );
    assert_eq!(killed.notes, a_whole_publication());
    assert_draft_whole(&killed);
    let again = killed
        .workspace
        .promote_draft("untitled", "notes/report.md");
    assert!(
        matches!(&again, Err(ChanError::PathAlreadyExists(path)) if path.starts_with("notes/report/")),
        "{again:?}"
    );
}

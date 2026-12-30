//! Tests of the rename log across a move that issues its items one at a
//! time: a reservation finished or dropped, the revision a preview expects,
//! the planning again of what is left of the move, the log's two counts of
//! its changes, the notes retained item by item, the reopen of those the
//! Windows folder path recorded, and their composition with the log as it
//! stands when they are visited.

use super::super::{
    rewrite_pin_hooks, Identity, RenamePlan, RewritePlan, RewritePreview, RewriteTarget, Workspace,
};
use super::{
    destinations, ComposedPlan, Composition, RetainedCandidate, RetainedItem, RetainedLinks,
};
use crate::error::ChanError;
use crate::library::Library;
use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tempfile::TempDir;

/// A registered workspace over an empty folder, opened, with an allowance
/// of 64 identity pins for every planning made while the guard lives, so no
/// test rests on the descriptor table. A test that names another allowance
/// sets it after, and keeps this guard.
fn fixture() -> (
    TempDir,
    TempDir,
    Arc<Workspace>,
    rewrite_pin_hooks::BudgetGuard,
) {
    let config = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let library = Library::open_at(config.path().join("config.toml")).unwrap();
    library.register_workspace(root.path()).unwrap();
    let workspace = library.open_workspace(root.path()).unwrap();
    let budget = rewrite_pin_hooks::budget(&workspace, 64);
    (config, root, workspace, budget)
}

/// Write each of `files` under `root`.
fn plant(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        std::fs::write(root.join(path), text).unwrap();
    }
}

/// A cancel that never answers yes.
fn never() -> bool {
    false
}

/// The rename log's revision as it stands.
fn revision(workspace: &Workspace) -> u64 {
    workspace.rename_log_revision.load(Ordering::Acquire)
}

/// The rename of `from` to `to` planned, with nothing changed.
fn planned(workspace: &Workspace, from: &str, to: &str) -> RenamePlan {
    workspace.plan_rename(from, to, None, &never).unwrap()
}

/// The link rewrite of `plans` planned, no note live.
fn preview_of(workspace: &Workspace, plans: &[RenamePlan]) -> RewritePreview {
    match workspace.preview_rewrite(plans, &|_| false, &never) {
        Ok(preview) => preview,
        Err(error) => panic!("planning failed: {error:?}"),
    }
}

/// One item of a move issued on `preview`: its reservation taken, its rename
/// made and recorded, and the reservation finished. Answers the record's
/// link rewrite and what `finish` answered.
fn issue(
    workspace: &Workspace,
    preview: &RewritePreview,
    plan: &RenamePlan,
) -> (RewritePlan, Option<u64>) {
    let Some(reservation) = preview.stands() else {
        panic!(
            "the preview did not stand for {} -> {}",
            plan.from_path(),
            plan.to_path()
        );
    };
    let renamed = workspace.rename_planned(plan);
    assert!(matches!(renamed, Ok(true)), "{renamed:?}");
    let recorded = workspace.record_renames(&[plan]);
    (recorded, reservation.finish())
}

/// Rows of [`RewritePreview::listed`]: each candidate's path at planning,
/// its planned path and whether it is live.
fn listing(rows: &[(&str, &str, bool)]) -> Vec<(String, String, bool)> {
    rows.iter()
        .map(|(now, planned, live)| (now.to_string(), planned.to_string(), *live))
        .collect()
}

/// The rename of `from` to `to` planned, made and recorded with no
/// reservation, the rename answering true: the plan, and the link rewrite
/// the record answers.
fn record_rename(workspace: &Workspace, from: &str, to: &str) -> (RenamePlan, RewritePlan) {
    let plan = planned(workspace, from, to);
    let renamed = workspace.rename_planned(&plan);
    assert!(matches!(renamed, Ok(true)), "{from} -> {to}: {renamed:?}");
    let recorded = workspace.record_renames(&[&plan]);
    (plan, recorded)
}

/// The one-call rename of `from` to `to`, which changes the log and runs
/// its own link pass.
fn one_call(workspace: &Workspace, from: &str, to: &str) {
    let renamed = workspace.rename_with_link_rewrite(from, to);
    assert!(renamed.is_ok(), "{from} -> {to}: {renamed:?}");
}

/// Another move's rename of `from` to `to`, recorded under a reservation of
/// its own and finished: a change of the log that writes no note.
fn foreign_record(workspace: &Workspace, from: &str, to: &str) {
    let plan = planned(workspace, from, to);
    let preview = preview_of(workspace, std::slice::from_ref(&plan));
    let (_, finished) = issue(workspace, &preview, &plan);
    assert!(
        finished.is_some(),
        "another move's reservation finished with no revision"
    );
}

/// A full rebuild across a stable pass, which clears the rename log.
fn clear(workspace: &Workspace) {
    let rebuilt = workspace.reindex(None);
    assert!(rebuilt.is_ok(), "{rebuilt:?}");
    assert_eq!(
        log_of(workspace),
        log(&[]),
        "a rebuild across a stable pass kept the rename log"
    );
}

/// The rename log's map as it stands.
fn log_of(workspace: &Workspace) -> HashMap<String, String> {
    workspace.rename_log.lock().unwrap().clone()
}

/// The rename log's count of its changes and that count at its last clear,
/// read under the log's mutex.
fn counts(workspace: &Workspace) -> (u64, u64) {
    let _log = workspace.rename_log.lock().unwrap();
    (
        workspace.rename_log_changes.load(Ordering::Relaxed),
        workspace.rename_log_cleared_at.load(Ordering::Relaxed),
    )
}

/// One item of a move issued on `preview` as [`issue`] issues it, its
/// reservation finished with a revision, and its notes retained into `into`.
/// Answers the record's link rewrite.
fn issue_retained(
    workspace: &Workspace,
    preview: &mut RewritePreview,
    into: &mut RetainedLinks,
    plan: &RenamePlan,
) -> RewritePlan {
    let (recorded, finished) = issue(workspace, preview, plan);
    assert!(
        finished.is_some(),
        "the reservation of {} -> {} finished with no revision",
        plan.from_path(),
        plan.to_path()
    );
    assert!(
        preview.retain(into, plan, &recorded),
        "the item {} -> {} was not retained",
        plan.from_path(),
        plan.to_path()
    );
    recorded
}

/// The retained prefix composed with the log, whose revision is even.
fn compose(workspace: &Workspace, retained: RetainedLinks) -> ComposedPlan {
    match RewritePlan::compose(workspace, retained) {
        Ok(plan) => plan,
        Err(_) => panic!("the retained prefix was not composed at an even revision"),
    }
}

/// A map from literal pairs: a rename log, or a plan's map.
fn log(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

/// A set of literal paths.
fn paths(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}

/// A retained item from literals: `pairs`, each of which moved a file, and
/// the count its record answered.
fn item(pairs: &[(&str, &str)], recorded_at: u64) -> RetainedItem {
    let pairs: Vec<(String, String)> = pairs
        .iter()
        .map(|(old, new)| (old.to_string(), new.to_string()))
        .collect();
    RetainedItem {
        moved: pairs.clone(),
        pairs,
        recorded_at,
    }
}

/// What `items` compose to with `log`, the rename log as read, the log's
/// count at its last clear and the release mark given.
fn composed_of(
    log: &HashMap<String, String>,
    cleared_at: u64,
    released_at: Option<u64>,
    items: &[RetainedItem],
) -> Composition {
    super::composed(log, cleared_at, released_at, items)
}

/// The rename log of `workspace` set from literals: its map, its count of
/// changes and that count at its last clear. Its revision stays even.
fn set_log(workspace: &Workspace, pairs: &[(&str, &str)], changes: u64, cleared_at: u64) {
    let mut map = workspace.rename_log.lock().unwrap();
    *map = log(pairs);
    workspace
        .rename_log_changes
        .store(changes, Ordering::Relaxed);
    workspace
        .rename_log_cleared_at
        .store(cleared_at, Ordering::Relaxed);
}

/// A retained prefix from literals: `items`, the release mark, and notes
/// that are no moved file, each with the old paths of the pairs it links
/// to, the graph vouching for that list, and each taken by the caller's
/// live check, so that only an uncertain translation refuses one.
fn prefix(
    items: Vec<RetainedItem>,
    released_at: u64,
    linking: &[(&str, &[&str])],
) -> RetainedLinks {
    RetainedLinks {
        items,
        candidates: linking
            .iter()
            .map(|(now, links)| RetainedCandidate {
                now: now.to_string(),
                links_to: paths(links),
                vouched: true,
                had_live: true,
                identity: Identity::Unpinned,
            })
            .collect(),
        released_at: Some(released_at),
    }
}

/// Each retained note's path at planning with the planned pairs it links
/// to, sorted by path.
fn noted(retained: &RetainedLinks) -> Vec<(String, Vec<String>)> {
    let mut notes: Vec<(String, Vec<String>)> = retained
        .candidates
        .iter()
        .map(|note| (note.now.clone(), note.links_to.iter().cloned().collect()))
        .collect();
    notes.sort();
    notes
}

/// Literal rows of [`noted`].
fn notes(rows: &[(&str, &[&str])]) -> Vec<(String, Vec<String>)> {
    rows.iter()
        .map(|(now, links)| {
            (
                now.to_string(),
                links.iter().map(|old| old.to_string()).collect(),
            )
        })
        .collect()
}

/// How many retained notes hold an identity pin.
fn pinned_notes(retained: &RetainedLinks) -> usize {
    retained
        .candidates
        .iter()
        .filter(|note| matches!(note.identity, Identity::Pinned(_)))
        .count()
}

/// Each target's path at planning, its path, whether it is live and whether
/// it holds a pin, in the order given.
fn rows(targets: &[RewriteTarget]) -> Vec<(String, String, bool, bool)> {
    targets
        .iter()
        .map(|target| {
            (
                target.planned_at().to_owned(),
                target.path().to_owned(),
                target.is_live(),
                target.pin_node().is_some(),
            )
        })
        .collect()
}

/// Literal rows of [`rows`].
fn handed(rows: &[(&str, &str, bool, bool)]) -> Vec<(String, String, bool, bool)> {
    rows.iter()
        .map(|(planned_at, path, live, pinned)| {
            (planned_at.to_string(), path.to_string(), *live, *pinned)
        })
        .collect()
}

/// The target planned at `planned_at` among `targets`.
fn target_at<'a>(targets: &'a [RewriteTarget], planned_at: &str) -> &'a RewriteTarget {
    let Some(target) = targets
        .iter()
        .find(|target| target.planned_at() == planned_at)
    else {
        panic!("no target planned at {planned_at}");
    };
    target
}

/// The node of the regular file at `path` now.
fn node_at(workspace: &Workspace, path: &str) -> crate::FileNode {
    match workspace.judge_file(path) {
        Ok(judgment) => judgment.node(),
        Err(error) => panic!("no file was judged at {path}: {error:?}"),
    }
}

/// Literal paths as owned strings.
fn named(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

/// A reservation finished once its rename is recorded answers the even
/// revision after the odd one it reserved, and the log's revision is that
/// one, not one further as a drop after it would leave it. The same preview
/// then stands again with no planning in between, and that reservation,
/// finished with nothing renamed, answers the next even revision.
#[test]
fn a_finished_reservation_answers_its_own_next_revision() {
    let (_config, root, workspace, _budget) = fixture();
    plant(root.path(), &[("a.md", "# a\n")]);
    let plan = planned(&workspace, "a.md", "b.md");
    let r = revision(&workspace);
    let preview = preview_of(&workspace, std::slice::from_ref(&plan));

    let Some(reservation) = preview.stands() else {
        panic!("a preview at the revision it read did not stand");
    };
    assert_eq!(revision(&workspace), r + 1);
    let renamed = workspace.rename_planned(&plan);
    assert!(matches!(renamed, Ok(true)), "{renamed:?}");
    let _ = workspace.record_renames(&[&plan]);
    assert_eq!(
        revision(&workspace),
        r + 1,
        "a record moved the revision under its reservation"
    );
    assert_eq!(reservation.finish(), Some(r + 2));
    assert_eq!(revision(&workspace), r + 2);

    let Some(second) = preview.stands() else {
        panic!("the preview did not stand at the revision its reservation finished at");
    };
    assert_eq!(revision(&workspace), r + 3);
    assert_eq!(second.finish(), Some(r + 4));
    assert_eq!(revision(&workspace), r + 4);
}

/// A one-call rename that changes the log while a reservation is held moves
/// the revision by two past the reserved one: the reservation's `finish`
/// then answers no revision and leaves the log's revision even, one past
/// what it found. The preview that answered the reservation stands no more,
/// and a preview planned after it stands.
#[test]
fn a_reservation_a_rename_crossed_finishes_with_no_value() {
    let (_config, root, workspace, _budget) = fixture();
    plant(root.path(), &[("a.md", "# a\n"), ("x.md", "# x\n")]);
    let plans = [planned(&workspace, "a.md", "b.md")];
    let r = revision(&workspace);
    let preview = preview_of(&workspace, &plans);

    let Some(reservation) = preview.stands() else {
        panic!("a preview at the revision it read did not stand");
    };
    assert_eq!(revision(&workspace), r + 1);
    let crossed = workspace.rename_with_link_rewrite("x.md", "y.md");
    assert!(crossed.is_ok(), "{crossed:?}");
    assert_eq!(revision(&workspace), r + 3);

    assert_eq!(
        reservation.finish(),
        None,
        "a reservation a rename crossed answered a revision"
    );
    assert_eq!(revision(&workspace), r + 4);
    assert!(
        preview.stands().is_none(),
        "a preview stood after a rename crossed its reservation"
    );
    assert_eq!(revision(&workspace), r + 4);

    let fresh = preview_of(&workspace, &plans);
    let Some(again) = fresh.stands() else {
        panic!("a preview planned after the crossed reservation did not stand");
    };
    assert_eq!(again.finish(), Some(r + 6));
}

/// A preview whose reservation was dropped does not stand again: a drop
/// tells it nothing. A preview whose reservation was finished stands for
/// its next item at the revision that `finish` answered, with no planning
/// in between, item after item, whether the item renamed or not; and it
/// does not stand once a one-call rename has changed the log.
#[test]
fn a_second_item_stands_at_the_revision_the_first_finished() {
    let (_config, root, workspace, _budget) = fixture();
    plant(
        root.path(),
        &[("a.md", "# a\n"), ("b.md", "# b\n"), ("x.md", "# x\n")],
    );
    let plans = [
        planned(&workspace, "a.md", "a2.md"),
        planned(&workspace, "b.md", "b2.md"),
    ];

    let dropped = preview_of(&workspace, &plans);
    let Some(reservation) = dropped.stands() else {
        panic!("a preview at the revision it read did not stand");
    };
    drop(reservation);
    assert!(
        dropped.stands().is_none(),
        "a preview whose reservation was dropped stood again"
    );

    let r = revision(&workspace);
    let preview = preview_of(&workspace, &plans);
    let (_, first) = issue(&workspace, &preview, &plans[0]);
    assert_eq!(first, Some(r + 2));
    assert_eq!(revision(&workspace), r + 2);

    let Some(second) = preview.stands() else {
        panic!("the preview did not stand for its second item with no replan");
    };
    assert_eq!(revision(&workspace), r + 3);
    assert_eq!(second.finish(), Some(r + 4));

    let Some(third) = preview.stands() else {
        panic!("the preview did not stand a third time");
    };
    assert_eq!(third.finish(), Some(r + 6));
    assert_eq!(revision(&workspace), r + 6);

    let crossed = workspace.rename_with_link_rewrite("x.md", "y.md");
    assert!(crossed.is_ok(), "{crossed:?}");
    assert_eq!(revision(&workspace), r + 8);
    assert!(
        preview.stands().is_none(),
        "a preview stood after a one-call rename changed the log"
    );
}

/// A replan made while a reservation of the same preview is held reads the
/// odd revision, so the preview does not stand; and since each planning
/// expects in a cell of its own, the held reservation's `finish`, which
/// still answers its own next revision, does not make the preview stand.
#[test]
fn a_preview_replanned_under_a_held_reservation_never_stands() {
    let (_config, root, workspace, _budget) = fixture();
    plant(root.path(), &[("a.md", "# a\n")]);
    let plans = [planned(&workspace, "a.md", "b.md")];
    let r = revision(&workspace);
    let mut preview = preview_of(&workspace, &plans);

    let Some(held) = preview.stands() else {
        panic!("a preview at the revision it read did not stand");
    };
    let replanned = preview.replan_suffix(&workspace, &plans, &|_| false, &never);
    assert!(matches!(replanned, Ok(())), "{replanned:?}");
    assert!(
        preview.stands().is_none(),
        "a preview replanned under a held reservation stood"
    );
    assert_eq!(revision(&workspace), r + 1);

    assert_eq!(held.finish(), Some(r + 2));
    assert!(
        preview.stands().is_none(),
        "a preview replanned under a held reservation stood once it was finished"
    );
    assert_eq!(revision(&workspace), r + 2);
}

/// A replan after a one-call rename changed the log reads the log and its
/// revision again: it lists the suffix's backlink and moved file and the
/// destination the log now names, and the preview stands. Its identity pins
/// stay within the allowance the preview read when it was first planned,
/// whatever the allowance a planning started now would read, on a second
/// replan as on the first.
#[test]
fn a_replan_reads_the_log_again_within_the_batchs_one_allowance() {
    let (_config, root, workspace, _budget) = fixture();
    plant(
        root.path(),
        &[
            ("z.md", "# z\n"),
            ("n.md", "see [z](z.md)\n"),
            ("x.md", "# x\n"),
        ],
    );
    workspace.reindex(None).unwrap();
    let plans = [planned(&workspace, "z.md", "z2.md")];
    let _two = rewrite_pin_hooks::budget(&workspace, 2);
    let mut preview = preview_of(&workspace, &plans);
    assert_eq!(
        preview.listed(),
        listing(&[("n.md", "n.md", false), ("z.md", "z2.md", false)])
    );
    assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 2);

    let _five = rewrite_pin_hooks::budget(&workspace, 5);
    let crossed = workspace.rename_with_link_rewrite("x.md", "y.md");
    assert!(crossed.is_ok(), "{crossed:?}");
    assert!(
        preview.stands().is_none(),
        "a preview stood after a one-call rename changed the log"
    );

    let replanned = preview.replan_suffix(&workspace, &plans, &|_| false, &never);
    assert!(matches!(replanned, Ok(())), "{replanned:?}");
    assert_eq!(
        preview.listed(),
        listing(&[
            ("n.md", "n.md", false),
            ("y.md", "y.md", false),
            ("z.md", "z2.md", false),
        ])
    );
    assert_eq!(
        rewrite_pin_hooks::live_pins(&workspace),
        2,
        "a replan took pins past the allowance its preview read"
    );
    let Some(reservation) = preview.stands() else {
        panic!("a replanned preview did not stand at the revision it read");
    };
    drop(reservation);

    let again = preview.replan_suffix(&workspace, &plans, &|_| false, &never);
    assert!(matches!(again, Ok(())), "{again:?}");
    assert_eq!(
        rewrite_pin_hooks::live_pins(&workspace),
        2,
        "a second replan took pins past the allowance its preview read"
    );
}

/// A replan whose cancel answers yes asks it once, before it reads the log,
/// and is refused as cancelled: the preview then holds no candidate and no
/// pin, and does not stand though the log's revision is still the one it
/// expected before. With no pair to plan and an empty log, where nothing
/// later in a planning would ask the cancel, the replan is refused the same
/// way.
#[test]
fn a_cancelled_replan_leaves_the_preview_empty_and_unable_to_stand() {
    let asks = Cell::new(0_usize);
    let cancelled = || {
        asks.set(asks.get() + 1);
        true
    };

    let (_config, root, workspace, _budget) = fixture();
    plant(
        root.path(),
        &[("z.md", "# z\n"), ("n.md", "see [z](z.md)\n")],
    );
    workspace.reindex(None).unwrap();
    let plans = [planned(&workspace, "z.md", "z2.md")];
    let read = revision(&workspace);
    let mut preview = preview_of(&workspace, &plans);
    assert_eq!(
        preview.listed(),
        listing(&[("n.md", "n.md", false), ("z.md", "z2.md", false)])
    );
    assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 2);

    let replanned = preview.replan_suffix(&workspace, &plans, &|_| false, &cancelled);
    assert!(
        matches!(replanned, Err(ChanError::Cancelled)),
        "{replanned:?}"
    );
    assert_eq!(asks.get(), 1, "a cancelled replan asked its cancel again");
    assert_eq!(preview.listed(), listing(&[]));
    assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 0);
    assert_eq!(revision(&workspace), read);
    assert!(
        preview.stands().is_none(),
        "a preview stood after its replan was cancelled"
    );
    assert_eq!(revision(&workspace), read);

    let (_config, _root, empty, _budget) = fixture();
    assert!(empty.rename_log.lock().unwrap().is_empty());
    let read = revision(&empty);
    let mut preview = preview_of(&empty, &[]);
    asks.set(0);
    let replanned = preview.replan_suffix(&empty, &[], &|_| false, &cancelled);
    assert!(
        matches!(replanned, Err(ChanError::Cancelled)),
        "{replanned:?}"
    );
    assert_eq!(asks.get(), 1);
    assert!(
        preview.stands().is_none(),
        "a preview with nothing to plan stood after its replan was cancelled"
    );
    assert_eq!(revision(&empty), read);
}

/// The count of the log's changes moves by one for each change of its map
/// (a record that recorded a pair, whose answer carries that count; a
/// one-call rename of a file; a one-call rename of a folder that holds no
/// file) and for nothing else: not a record with no pair, whose answer
/// carries the count as it stands, not a reservation finished with nothing
/// renamed, and not a rebuild, whether it kept the log or cleared it. The
/// count kept at the last clear moves only where a rebuild cleared the log,
/// to the count of changes then.
#[test]
fn only_mapping_changes_advance_the_change_count() {
    let (_config, root, workspace, _budget) = fixture();
    plant(root.path(), &[("a.md", "# a\n"), ("c.md", "# c\n")]);
    std::fs::create_dir(root.path().join("empty")).unwrap();
    assert_eq!(counts(&workspace), (0, 0));

    let (_, recorded) = record_rename(&workspace, "a.md", "b.md");
    assert_eq!(counts(&workspace), (1, 0), "after a record with a pair");
    assert_eq!(recorded.recorded_at, 1);

    one_call(&workspace, "c.md", "d.md");
    assert_eq!(
        counts(&workspace),
        (2, 0),
        "after a one-call rename of a file"
    );

    one_call(&workspace, "empty", "void");
    assert_eq!(
        counts(&workspace),
        (3, 0),
        "after a one-call rename of a folder that holds no file"
    );
    assert_eq!(
        log_of(&workspace),
        log(&[("a.md", "b.md"), ("c.md", "d.md"), ("empty", "void")])
    );

    let unrecorded = workspace.record_renames(&[]);
    assert_eq!(unrecorded.recorded_at, 3);
    assert_eq!(counts(&workspace), (3, 0), "after a record with no pair");

    let plans = [planned(&workspace, "b.md", "b2.md")];
    let preview = preview_of(&workspace, &plans);
    let Some(reservation) = preview.stands() else {
        panic!("a preview at the revision it read did not stand");
    };
    assert!(reservation.finish().is_some());
    assert_eq!(
        counts(&workspace),
        (3, 0),
        "after a reservation finished with nothing renamed"
    );

    let Some(held) = preview.stands() else {
        panic!("the preview did not stand at the revision its reservation finished at");
    };
    let rebuilt = workspace.reindex(None);
    assert!(rebuilt.is_ok(), "{rebuilt:?}");
    assert_eq!(
        log_of(&workspace).len(),
        3,
        "a rebuild under a held reservation cleared the log"
    );
    assert_eq!(
        counts(&workspace),
        (3, 0),
        "after a rebuild that kept the log"
    );
    assert!(held.finish().is_some());

    clear(&workspace);
    assert_eq!(
        counts(&workspace),
        (3, 3),
        "after a rebuild that cleared the log"
    );
}

/// A move of two items, `a.md -> a2.md` and `z.md -> z2.md`, planned over
/// one note that links the first, two that link the second and an unlinked
/// `x.md`, with its first item issued and retained: the plans, the preview,
/// the retained prefix and the first record's link rewrite. The caller sets
/// an allowance of five pins first, which holds every candidate: four of
/// them leave with the first item, and the second item's file stays.
fn two_items_first_retained(
    root: &Path,
    workspace: &Workspace,
) -> ([RenamePlan; 2], RewritePreview, RetainedLinks, RewritePlan) {
    plant(
        root,
        &[
            ("a.md", "# a\n"),
            ("z.md", "# z\n"),
            ("n1.md", "see [a](a.md)\n"),
            ("n2.md", "see [z](z.md)\n"),
            ("n3.md", "see [z](z.md)\n"),
            ("x.md", "# x\n"),
        ],
    );
    workspace.reindex(None).unwrap();
    let plans = [
        planned(workspace, "a.md", "a2.md"),
        planned(workspace, "z.md", "z2.md"),
    ];
    let mut preview = preview_of(workspace, &plans);
    assert_eq!(
        preview.listed(),
        listing(&[
            ("a.md", "a2.md", false),
            ("n1.md", "n1.md", false),
            ("n2.md", "n2.md", false),
            ("n3.md", "n3.md", false),
            ("z.md", "z2.md", false),
        ])
    );
    assert_eq!(rewrite_pin_hooks::live_pins(workspace), 5);
    let mut retained = RetainedLinks::new();
    let recorded = issue_retained(workspace, &mut preview, &mut retained, &plans[0]);
    assert_eq!(
        preview.retained_pins, 4,
        "the pins that left the preview with the first item"
    );
    assert_eq!(pinned_notes(&retained), 4);
    assert_eq!(rewrite_pin_hooks::live_pins(workspace), 5);
    (plans, preview, retained, recorded)
}

/// A replan of the items not yet renamed, once an item is retained, lists
/// no path the move already holds: not a retained note's path, and not the
/// retained moved file's new path, though the log names it as a
/// destination. It lists the destination another rename gave the log and
/// the suffix's own file, and takes pins only within what the retained
/// notes left of the move's one allowance, so the suffix's file goes
/// unpinned. The retained pins stay open, the preview stands, and a second
/// replan takes off the retained pins once more, not twice.
#[test]
fn a_suffix_replan_plans_only_what_the_batch_does_not_hold() {
    let (_config, root, workspace, _budget) = fixture();
    let _five = rewrite_pin_hooks::budget(&workspace, 5);
    let (plans, mut preview, retained, _) = two_items_first_retained(root.path(), &workspace);

    one_call(&workspace, "x.md", "y.md");
    assert!(
        preview.stands().is_none(),
        "a preview stood after a one-call rename changed the log"
    );

    let replanned = preview.replan_suffix(&workspace, &plans[1..], &|_| false, &never);
    assert!(matches!(replanned, Ok(())), "{replanned:?}");
    assert_eq!(
        preview.listed(),
        listing(&[("y.md", "y.md", false), ("z.md", "z2.md", false)])
    );
    let pinned: Vec<(&str, bool)> = preview
        .candidates
        .iter()
        .map(|candidate| {
            (
                candidate.now.as_str(),
                matches!(candidate.identity, Identity::Pinned(_)),
            )
        })
        .collect();
    assert_eq!(pinned, [("y.md", true), ("z.md", false)]);
    assert_eq!(
        rewrite_pin_hooks::live_pins(&workspace),
        5,
        "the retained pins and the replan's are not the move's one allowance"
    );
    assert_eq!(pinned_notes(&retained), 4, "a replan let a retained pin go");
    let Some(reservation) = preview.stands() else {
        panic!("a replanned preview did not stand at the revision it read");
    };
    assert!(reservation.finish().is_some());

    let again = preview.replan_suffix(&workspace, &plans[1..], &|_| false, &never);
    assert!(matches!(again, Ok(())), "{again:?}");
    assert_eq!(
        preview.listed(),
        listing(&[("y.md", "y.md", false), ("z.md", "z2.md", false)])
    );
    assert_eq!(
        rewrite_pin_hooks::live_pins(&workspace),
        5,
        "a second replan did not stay within the move's one allowance"
    );
}

/// A replan that fails leaves the preview with no candidate, no pin and no
/// item, so that it does not stand though the log's revision is still the
/// one it expected, and a later `retain` of a suffix plan takes nothing.
/// The retained prefix is whole: marked released and composed, it hands out
/// the moved file at its new path with its pin, and each retained backlink.
#[test]
fn a_failed_replan_leaves_the_prefix_whole_and_the_preview_unable_to_stand() {
    let (_config, root, workspace, _budget) = fixture();
    let _five = rewrite_pin_hooks::budget(&workspace, 5);
    let (plans, mut preview, mut retained, recorded) =
        two_items_first_retained(root.path(), &workspace);
    let expected = preview.expected.load(Ordering::Acquire);
    assert_eq!(revision(&workspace), expected);

    let replanned = preview.replan_suffix(&workspace, &plans[1..], &|_| false, &|| true);
    assert!(
        matches!(replanned, Err(ChanError::Cancelled)),
        "{replanned:?}"
    );
    assert_eq!(preview.listed(), listing(&[]));
    assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 4);
    assert_eq!(revision(&workspace), expected);
    assert!(
        preview.stands().is_none(),
        "a preview stood after its replan failed"
    );
    assert_eq!(revision(&workspace), expected);
    assert!(
        !preview.retain(&mut retained, &plans[1], &recorded),
        "a preview whose replan failed still held an item to retain"
    );
    assert_eq!(retained.items.len(), 1);

    retained.mark_released(&workspace);
    let mut composed = compose(&workspace, retained);
    let targets = composed.targets();
    assert_eq!(
        rows(&targets),
        handed(&[
            ("a.md", "a2.md", false, true),
            ("n1.md", "n1.md", false, true),
            ("n2.md", "n2.md", false, true),
            ("n3.md", "n3.md", false, true),
        ])
    );
    assert_eq!(composed.conflicts(), named(&[]));
    assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 4);
}

/// `retain` takes a planned item once, and only for a plan with the item's
/// source and destination both: it answers false, taking nothing, for a
/// plan from the item's source to another destination and for a plan from
/// another source to the item's destination; true for the plan that
/// renamed; and false, with the prefix and the count of retained pins as
/// they were, for the same plan again and for a plan the preview does not
/// hold.
#[test]
fn retain_takes_an_item_once_and_only_where_it_matches() {
    let (_config, root, workspace, _budget) = fixture();
    plant(
        root.path(),
        &[
            ("a.md", "# a\n"),
            ("n.md", "see [a](a.md)\n"),
            ("q.md", "# q\n"),
        ],
    );
    workspace.reindex(None).unwrap();
    let plans = [planned(&workspace, "a.md", "a2.md")];
    let other_destination = planned(&workspace, "a.md", "a3.md");
    let other_source = planned(&workspace, "q.md", "a2.md");
    let stranger = planned(&workspace, "q.md", "q2.md");
    let mut preview = preview_of(&workspace, &plans);
    let (recorded, _) = issue(&workspace, &preview, &plans[0]);

    let mut retained = RetainedLinks::new();
    assert!(
        !preview.retain(&mut retained, &other_destination, &recorded),
        "a plan to another destination was retained as the item"
    );
    assert!(
        !preview.retain(&mut retained, &other_source, &recorded),
        "a plan from another source was retained as the item"
    );
    assert_eq!(retained.items.len(), 0);
    assert_eq!(preview.retained_pins, 0);
    assert_eq!(noted(&retained), notes(&[]));

    assert!(
        preview.retain(&mut retained, &plans[0], &recorded),
        "the item that renamed was not retained"
    );
    assert_eq!(preview.retained_pins, 2);
    assert_eq!(
        noted(&retained),
        notes(&[("a.md", &[]), ("n.md", &["a.md"])])
    );

    assert!(
        !preview.retain(&mut retained, &plans[0], &recorded),
        "an item was retained twice"
    );
    assert!(
        !preview.retain(&mut retained, &stranger, &recorded),
        "a plan the preview does not hold was retained"
    );
    assert_eq!(retained.items.len(), 1);
    assert_eq!(preview.retained_pins, 2);
    assert_eq!(
        noted(&retained),
        notes(&[("a.md", &[]), ("n.md", &["a.md"])])
    );
}

/// `retain` moves out the item's own file and every candidate planning
/// reached as a backlink or as a destination, whichever item it reached
/// them through, each with the planned pairs the graph knew it to link to,
/// a wiki link's stem counted as its `.md` path. The item keeps its pair,
/// its moved file and the count its record answered. The other item's file
/// stays in the preview, which counts each pin that left and holds the
/// moved file's new path. On the Windows folder path a folder item's file
/// leaves as a record, which counts as a pin does though it holds no
/// handle, and which a composition made with no reopen refuses, naming the
/// file by its new path.
#[test]
fn retain_takes_the_items_file_and_every_backlink_and_destination() {
    {
        let (_config, root, workspace, _budget) = fixture();
        plant(
            root.path(),
            &[
                ("a.md", "# a\n"),
                ("z.md", "# z\n"),
                ("n1.md", "see [a](a.md)\n"),
                ("n2.md", "see [z](z.md)\n"),
                ("w.md", "see [[a]]\n"),
                ("o.md", "# o\n"),
            ],
        );
        workspace.reindex(None).unwrap();
        let _ = record_rename(&workspace, "o.md", "d.md");
        let plans = [
            planned(&workspace, "a.md", "a2.md"),
            planned(&workspace, "z.md", "z2.md"),
        ];
        let mut preview = preview_of(&workspace, &plans);
        assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 6);
        let mut retained = RetainedLinks::new();
        let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[0]);

        assert_eq!(
            noted(&retained),
            notes(&[
                ("a.md", &[]),
                ("d.md", &[]),
                ("n1.md", &["a.md"]),
                ("n2.md", &["z.md"]),
                ("w.md", &["a.md"]),
            ])
        );
        let [kept] = retained.items.as_slice() else {
            panic!("the prefix holds {} items", retained.items.len());
        };
        let pair = [("a.md".to_string(), "a2.md".to_string())];
        assert_eq!(kept.pairs, pair);
        assert_eq!(kept.moved, pair);
        assert_eq!(kept.recorded_at, 2);
        assert_eq!(preview.listed(), listing(&[("z.md", "z2.md", false)]));
        assert_eq!(preview.retained_pins, 5);
        assert_eq!(pinned_notes(&retained), 5);
        assert!(
            preview
                .retained_paths
                .as_ref()
                .is_some_and(|held| held.contains("a2.md")),
            "the moved file's new path is not held: {:?}",
            preview.retained_paths
        );
    }

    {
        let (_config, root, workspace, _budget) = fixture();
        std::fs::create_dir(root.path().join("d")).unwrap();
        std::fs::create_dir(root.path().join("e")).unwrap();
        plant(root.path(), &[("d/a.md", "# a\n")]);
        let plans = [planned(&workspace, "d", "e/d")];
        let windows = rewrite_pin_hooks::windows_folder_path(&workspace);
        let mut preview = preview_of(&workspace, &plans);
        drop(windows);
        assert_eq!(
            rewrite_pin_hooks::live_pins(&workspace),
            0,
            "a folder's file was pinned at planning on the Windows folder path"
        );
        let mut retained = RetainedLinks::new();
        let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[0]);
        assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 0);
        assert_eq!(
            preview.retained_pins, 1,
            "a retained record holds no place in the allowance"
        );

        retained.mark_released(&workspace);
        let mut composed = compose(&workspace, retained);
        assert_eq!(rows(&composed.targets()), handed(&[]));
        assert_eq!(composed.conflicts(), named(&["e/d/a.md"]));
    }
}

/// The link rewrite of `plans` planned with the Windows folder path
/// selected, no note live: a file a folder item holds is recorded, not
/// pinned.
fn folder_path_preview_of(workspace: &Workspace, plans: &[RenamePlan]) -> RewritePreview {
    let _windows = rewrite_pin_hooks::windows_folder_path(workspace);
    preview_of(workspace, plans)
}

/// How many retained notes are records of the Windows folder path.
fn recorded_notes(retained: &RetainedLinks) -> usize {
    retained
        .candidates
        .iter()
        .filter(|note| matches!(note.identity, Identity::Recorded(_)))
        .count()
}

/// A move of the folder `d` to `e/d`, the folder holding each of `files`,
/// planned with the Windows folder path selected, issued and retained: the
/// retained prefix, each file in it a record and none pinned.
fn folder_item_retained(
    root: &Path,
    workspace: &Workspace,
    files: &[(&str, &str)],
) -> RetainedLinks {
    std::fs::create_dir(root.join("d")).unwrap();
    std::fs::create_dir(root.join("e")).unwrap();
    plant(root, files);
    let plans = [planned(workspace, "d", "e/d")];
    let mut preview = folder_path_preview_of(workspace, &plans);
    let mut retained = RetainedLinks::new();
    let _ = issue_retained(workspace, &mut preview, &mut retained, &plans[0]);
    assert_eq!(
        recorded_notes(&retained),
        files.len(),
        "not every file of the folder left as a record"
    );
    assert_eq!(
        rewrite_pin_hooks::live_pins(workspace),
        0,
        "a folder's file was pinned on the Windows folder path"
    );
    retained
}

/// A move of the file `t.md` to `e/t.md` and of the folder `d` to `e/d`,
/// the folder's file `d/a.md` linking `t.md`, planned with the Windows
/// folder path selected, its first item issued and retained: the plans, the
/// preview and the retained prefix. The folder's file left with the first
/// item, as a backlink and as a record; the moved file left with its pin.
fn file_then_folder_first_retained(
    root: &Path,
    workspace: &Workspace,
) -> ([RenamePlan; 2], RewritePreview, RetainedLinks) {
    std::fs::create_dir(root.join("d")).unwrap();
    std::fs::create_dir(root.join("e")).unwrap();
    plant(root, &[("t.md", "# t\n"), ("d/a.md", "see [t](../t.md)\n")]);
    workspace.reindex(None).unwrap();
    let plans = [
        planned(workspace, "t.md", "e/t.md"),
        planned(workspace, "d", "e/d"),
    ];
    let mut preview = folder_path_preview_of(workspace, &plans);
    let mut retained = RetainedLinks::new();
    let _ = issue_retained(workspace, &mut preview, &mut retained, &plans[0]);
    assert_eq!(
        noted(&retained),
        notes(&[("d/a.md", &["t.md"]), ("t.md", &[])])
    );
    assert_eq!(preview.listed(), listing(&[]));
    assert_eq!(
        (recorded_notes(&retained), pinned_notes(&retained)),
        (1, 1),
        "the folder's file did not leave as a record, or the moved file with its pin"
    );
    assert_eq!(rewrite_pin_hooks::live_pins(workspace), 1);
    (plans, preview, retained)
}

/// On the Windows folder path a move of two folder items keeps each
/// folder's file as a record, holding no handle, from planning until its
/// last item is retained: the first item's record leaves with it and counts
/// in the allowance as a pin does, the second item stands with no planning
/// in between and its folder renames, and one reopen of the retained
/// records then pins each file at the path the move gave it. The composed
/// plan hands both files out at their new paths, each with the pin of the
/// file now there.
#[test]
fn two_folder_items_keep_their_records_until_the_batch_reopens_them() {
    let (_config, root, workspace, _budget) = fixture();
    for folder in ["d1", "d2", "e"] {
        std::fs::create_dir(root.path().join(folder)).unwrap();
    }
    plant(root.path(), &[("d1/a.md", "# a\n"), ("d2/b.md", "# b\n")]);
    let plans = [
        planned(&workspace, "d1", "e/d1"),
        planned(&workspace, "d2", "e/d2"),
    ];
    let mut preview = folder_path_preview_of(&workspace, &plans);
    assert_eq!(
        preview.listed(),
        listing(&[
            ("d1/a.md", "e/d1/a.md", false),
            ("d2/b.md", "e/d2/b.md", false),
        ])
    );
    assert_eq!(
        rewrite_pin_hooks::live_pins(&workspace),
        0,
        "a folder's file was pinned at planning on the Windows folder path"
    );

    let mut retained = RetainedLinks::new();
    let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[0]);
    assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 0);
    assert_eq!(preview.retained_pins, 1);
    assert_eq!(
        preview.listed(),
        listing(&[("d2/b.md", "e/d2/b.md", false)])
    );

    let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[1]);
    assert_eq!(
        rewrite_pin_hooks::live_pins(&workspace),
        0,
        "a record was pinned before the move's last item was retained"
    );
    assert_eq!(preview.retained_pins, 2);
    assert_eq!(preview.listed(), listing(&[]));
    assert_eq!(recorded_notes(&retained), 2);

    retained.reopen_records(&workspace, &never);
    assert_eq!(
        rewrite_pin_hooks::live_pins(&workspace),
        2,
        "the reopen did not pin each recorded file at the path the move gave it"
    );
    assert_eq!(pinned_notes(&retained), 2);

    retained.mark_released(&workspace);
    let mut composed = compose(&workspace, retained);
    let targets = composed.targets();
    assert_eq!(
        rows(&targets),
        handed(&[
            ("d1/a.md", "e/d1/a.md", false, true),
            ("d2/b.md", "e/d2/b.md", false, true),
        ])
    );
    assert_eq!(
        target_at(&targets, "d1/a.md").pin_node(),
        Some(node_at(&workspace, "e/d1/a.md")),
        "the first folder's file is not pinned as the file at its new path"
    );
    assert_eq!(
        target_at(&targets, "d2/b.md").pin_node(),
        Some(node_at(&workspace, "e/d2/b.md")),
        "the second folder's file is not pinned as the file at its new path"
    );
    assert_eq!(composed.conflicts(), named(&[]));
    assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 2);
}

/// A retained record becomes a pin only as the file planning read, at the
/// path the move knows that file to have, and only within the move's
/// cutoff. On the Windows folder path: a folder's file that holds other
/// bytes at its new name is refused and named as a conflict by that name,
/// while the folder's other file is reopened; a cancel that answers yes to
/// its first ask alone leaves that record and every later one unpinned; a
/// reopen whose cancel answers yes every time pins nothing, and every
/// record's note is a conflict, as for a move that never reopens. A
/// folder's file that left with an earlier item as a backlink is reopened
/// at its old name where its folder did not rename, whatever another writer
/// put at its planned name, and at its new name where its folder renamed
/// after it left.
#[test]
fn a_record_is_reopened_only_as_the_file_planning_read() {
    let both: [(&str, &str); 2] = [("d/a.md", "# a\n"), ("d/b.md", "# b\n")];

    // Other bytes of the same length, written into the moved file.
    {
        let (_config, root, workspace, _budget) = fixture();
        let mut retained = folder_item_retained(root.path(), &workspace, &both);
        std::fs::write(root.path().join("e/d/a.md"), "# z\n").unwrap();
        retained.reopen_records(&workspace, &never);
        assert_eq!(
            rewrite_pin_hooks::live_pins(&workspace),
            1,
            "a file holding other bytes was reopened as the recorded file's pin, or the \
             untouched file was not reopened"
        );
        retained.mark_released(&workspace);
        let mut composed = compose(&workspace, retained);
        let targets = composed.targets();
        assert_eq!(
            rows(&targets),
            handed(&[("d/b.md", "e/d/b.md", false, true)])
        );
        assert_eq!(
            target_at(&targets, "d/b.md").pin_node(),
            Some(node_at(&workspace, "e/d/b.md"))
        );
        assert_eq!(composed.conflicts(), named(&["e/d/a.md"]));
        assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 1);
    }

    // A cancel that answers yes to its first ask and no from then on.
    {
        let (_config, root, workspace, _budget) = fixture();
        let mut retained = folder_item_retained(root.path(), &workspace, &both);
        let asked = Cell::new(0_u32);
        let first_ask_alone = || {
            asked.set(asked.get() + 1);
            asked.get() == 1
        };
        retained.reopen_records(&workspace, &first_ask_alone);
        assert_eq!(
            rewrite_pin_hooks::live_pins(&workspace),
            0,
            "a record was reopened after the cancel had answered yes"
        );
        retained.mark_released(&workspace);
        let mut composed = compose(&workspace, retained);
        assert_eq!(rows(&composed.targets()), handed(&[]));
        assert_eq!(composed.conflicts(), named(&["e/d/a.md", "e/d/b.md"]));
    }

    // A cancel that answers yes every time, as at the move's cutoff.
    {
        let (_config, root, workspace, _budget) = fixture();
        let mut retained = folder_item_retained(root.path(), &workspace, &both);
        retained.reopen_records(&workspace, &|| true);
        assert_eq!(
            rewrite_pin_hooks::live_pins(&workspace),
            0,
            "a reopen past the move's cutoff kept a pin"
        );
        retained.mark_released(&workspace);
        let mut composed = compose(&workspace, retained);
        assert_eq!(rows(&composed.targets()), handed(&[]));
        assert_eq!(composed.conflicts(), named(&["e/d/a.md", "e/d/b.md"]));
    }

    // No reopen at all.
    {
        let (_config, root, workspace, _budget) = fixture();
        let mut retained = folder_item_retained(root.path(), &workspace, &both);
        retained.mark_released(&workspace);
        let mut composed = compose(&workspace, retained);
        assert_eq!(rows(&composed.targets()), handed(&[]));
        assert_eq!(composed.conflicts(), named(&["e/d/a.md", "e/d/b.md"]));
        assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 0);
    }

    // The folder never renamed: its file is where planning read it, and
    // another writer's file of the same bytes is at its planned name.
    {
        let (_config, root, workspace, _budget) = fixture();
        let (_plans, _preview, mut retained) =
            file_then_folder_first_retained(root.path(), &workspace);
        std::fs::create_dir(root.path().join("e/d")).unwrap();
        plant(root.path(), &[("e/d/a.md", "see [t](../t.md)\n")]);
        retained.reopen_records(&workspace, &never);
        assert_eq!(
            rewrite_pin_hooks::live_pins(&workspace),
            2,
            "the folder's file was not reopened at its old name"
        );
        retained.mark_released(&workspace);
        let mut composed = compose(&workspace, retained);
        let targets = composed.targets();
        assert_eq!(
            rows(&targets),
            handed(&[
                ("d/a.md", "d/a.md", false, true),
                ("t.md", "e/t.md", false, true),
            ])
        );
        assert_eq!(
            target_at(&targets, "d/a.md").pin_node(),
            Some(node_at(&workspace, "d/a.md")),
            "the folder's file is not pinned as the file at its old name"
        );
        assert_eq!(composed.conflicts(), named(&[]));
    }

    // The folder renamed after its file had left with the first item.
    {
        let (_config, root, workspace, _budget) = fixture();
        let (plans, mut preview, mut retained) =
            file_then_folder_first_retained(root.path(), &workspace);
        let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[1]);
        assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 1);
        retained.reopen_records(&workspace, &never);
        assert_eq!(
            rewrite_pin_hooks::live_pins(&workspace),
            2,
            "the folder's file was not reopened at its new name"
        );
        retained.mark_released(&workspace);
        let mut composed = compose(&workspace, retained);
        let targets = composed.targets();
        assert_eq!(
            rows(&targets),
            handed(&[
                ("d/a.md", "e/d/a.md", false, true),
                ("t.md", "e/t.md", false, true),
            ])
        );
        assert_eq!(
            target_at(&targets, "d/a.md").pin_node(),
            Some(node_at(&workspace, "e/d/a.md")),
            "the folder's file is not pinned as the file at its new name"
        );
        assert_eq!(composed.conflicts(), named(&[]));
    }
}

/// A move of one item, `a.md -> b.md`, planned over `a.md` and the notes
/// `backlinks` gives (each planted with its text), issued and retained, the
/// preview dropped: the retained prefix, not marked released. The rename
/// log's count of changes is 1, its record's.
fn one_item_retained(
    root: &Path,
    workspace: &Workspace,
    backlinks: &[(&str, &str)],
) -> RetainedLinks {
    plant(root, &[("a.md", "# a\n")]);
    plant(root, backlinks);
    workspace.reindex(None).unwrap();
    let plans = [planned(workspace, "a.md", "b.md")];
    let mut preview = preview_of(workspace, &plans);
    let mut retained = RetainedLinks::new();
    let recorded = issue_retained(workspace, &mut preview, &mut retained, &plans[0]);
    assert_eq!(recorded.recorded_at, 1);
    assert_eq!(counts(workspace), (1, 0));
    retained
}

/// A pair a clear took out of the log is entered again under a mapping the
/// log recorded after the clear, each read once: the newer rename onto the
/// pair's freed old name keeps its own destination, so a link to the newer
/// rename's source goes to the freed name and a link to the pair's old path
/// goes to the pair's new path, where the moved file is.
#[test]
fn a_cleared_pair_composes_under_a_newer_mapping() {
    let (_config, root, workspace, _budget) = fixture();
    plant(root.path(), &[("x.md", "# x\n")]);
    let mut retained = one_item_retained(
        root.path(),
        &workspace,
        &[("n.md", "[a](a.md) [x](x.md)\n")],
    );
    retained.mark_released(&workspace);
    assert_eq!(retained.released_at, Some(1));
    clear(&workspace);
    assert_eq!(counts(&workspace), (1, 1));
    one_call(&workspace, "x.md", "a.md");
    assert_eq!(counts(&workspace), (2, 1));
    assert_eq!(log_of(&workspace), log(&[("x.md", "a.md")]));

    let mut composed = compose(&workspace, retained);
    assert_eq!(
        composed.plan().effective,
        log(&[("x.md", "a.md"), ("a.md", "b.md")])
    );
    assert_eq!(composed.plan().moved, log(&[("b.md", "a.md")]));
    assert_eq!(
        composed
            .plan()
            .rewrite("n.md", "[a](a.md) [x](x.md)\n")
            .as_deref(),
        Some("[a](b.md) [x](a.md)\n")
    );
    let targets = composed.targets();
    assert_eq!(composed.conflicts(), named(&[]));
    assert_eq!(
        composed.path_of(target_at(&targets, "a.md")).as_deref(),
        Some("b.md")
    );
}

/// A pair a clear took out of the log follows a rename the log recorded
/// after the clear from the pair's new path: the moved file is at that
/// rename's destination, where its relative links still resolve from the
/// folder it was planned in, and a link to its old path goes there.
#[test]
fn a_cleared_pair_follows_a_later_mapping_of_its_destination() {
    let (_config, root, workspace, _budget) = fixture();
    for folder in ["x", "y", "z"] {
        std::fs::create_dir(root.path().join(folder)).unwrap();
    }
    plant(
        root.path(),
        &[("x/a.md", "# a\n"), ("r.md", "[a](x/a.md)\n")],
    );
    workspace.reindex(None).unwrap();
    let plans = [planned(&workspace, "x/a.md", "y/b.md")];
    let mut preview = preview_of(&workspace, &plans);
    let mut retained = RetainedLinks::new();
    let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[0]);
    retained.mark_released(&workspace);
    clear(&workspace);
    one_call(&workspace, "y/b.md", "z/c.md");
    assert_eq!(counts(&workspace), (2, 1));

    let mut composed = compose(&workspace, retained);
    assert_eq!(
        composed.plan().effective,
        log(&[("y/b.md", "z/c.md"), ("x/a.md", "z/c.md")])
    );
    let targets = composed.targets();
    assert_eq!(composed.conflicts(), named(&[]));
    assert_eq!(
        composed.path_of(target_at(&targets, "x/a.md")).as_deref(),
        Some("z/c.md")
    );
    assert_eq!(
        composed.plan().rewrite("z/c.md", "[s](s.md)\n").as_deref(),
        Some("[s](../x/s.md)\n"),
        "the moved file's relative link was not resolved from the folder it was planned in"
    );
    assert_eq!(
        composed.plan().rewrite("r.md", "[a](x/a.md)\n").as_deref(),
        Some("[a](z/c.md)\n")
    );
}

/// Two items a clear took out of the log are entered again in the order
/// their events happened: closed among themselves first, then each taken
/// once through what the log recorded after the clear. A rename of the
/// first item's file onto the second item's freed old name leaves a link to
/// the first item's old path at that name, and a link to the second item's
/// old path at the second item's new path; each moved file is at the path
/// the composed map gives its old path. The mirror history, on literals,
/// composes the same way.
#[test]
fn two_items_compose_in_event_order_under_a_rename_onto_a_freed_name() {
    let (_config, root, workspace, _budget) = fixture();
    plant(
        root.path(),
        &[
            ("a.md", "# a\n"),
            ("p.md", "# p\n"),
            ("n.md", "[a](a.md) [p](p.md)\n"),
        ],
    );
    workspace.reindex(None).unwrap();
    let plans = [
        planned(&workspace, "a.md", "b.md"),
        planned(&workspace, "p.md", "q.md"),
    ];
    let mut preview = preview_of(&workspace, &plans);
    let mut retained = RetainedLinks::new();
    let first = issue_retained(&workspace, &mut preview, &mut retained, &plans[0]);
    let second = issue_retained(&workspace, &mut preview, &mut retained, &plans[1]);
    assert_eq!((first.recorded_at, second.recorded_at), (1, 2));
    retained.mark_released(&workspace);
    assert_eq!(retained.released_at, Some(2));
    clear(&workspace);
    one_call(&workspace, "b.md", "p.md");
    assert_eq!(counts(&workspace), (3, 2));
    assert_eq!(log_of(&workspace), log(&[("b.md", "p.md")]));

    let mut composed = compose(&workspace, retained);
    assert_eq!(
        composed.plan().effective,
        log(&[("b.md", "p.md"), ("a.md", "p.md"), ("p.md", "q.md")])
    );
    assert_eq!(
        composed
            .plan()
            .rewrite("n.md", "[a](a.md) [p](p.md)\n")
            .as_deref(),
        Some("[a](p.md) [p](q.md)\n")
    );
    assert_eq!(
        composed.plan().moved,
        log(&[("p.md", "a.md"), ("q.md", "p.md")])
    );
    let targets = composed.targets();
    assert_eq!(composed.conflicts(), named(&[]));
    assert_eq!(
        composed.path_of(target_at(&targets, "a.md")).as_deref(),
        Some("p.md")
    );
    assert_eq!(
        composed.path_of(target_at(&targets, "p.md")).as_deref(),
        Some("q.md")
    );

    let mirror = composed_of(
        &log(&[("Q", "A")]),
        2,
        Some(2),
        &[item(&[("P", "Q")], 1), item(&[("A", "B")], 2)],
    );
    assert_eq!(
        mirror.plan.effective,
        log(&[("Q", "A"), ("P", "A"), ("A", "B")])
    );
    assert_eq!(mirror.plan.moved, log(&[("A", "P"), ("B", "A")]));
    assert_eq!(mirror.uncertain, paths(&[]));
}

/// A later pair of the move that renames a file again from where an earlier
/// pair left it closes the earlier pair before the log is looked at: both
/// old paths map to the last path, and the file is one moved file, taken by
/// its first old path at its last path.
#[test]
fn a_later_pair_of_the_batch_closes_an_earlier_one_before_the_log() {
    let items = [item(&[("A", "B")], 1), item(&[("B", "C")], 2)];
    assert_eq!(destinations(&items), log(&[("A", "C")]));
    let composition = composed_of(&log(&[]), 2, Some(2), &items);
    assert_eq!(composition.plan.effective, log(&[("A", "C"), ("B", "C")]));
    assert_eq!(composition.plan.moved, log(&[("C", "A")]));
    assert_eq!(composition.uncertain, paths(&[]));
}

/// A rename the move did not make, recorded after the move's release and
/// then erased by a clear, makes the pair a conflict, since where it took
/// the moved file is lost. Composed after it: nothing is handed out, the
/// moved file is named by the path the move gave it, every note that links
/// to the pair is named, and each refused note's pin is let go. Composed
/// before it: the notes handed out stay handed out and uncounted, each
/// visit is refused, the moved target keeps the name it was handed out by,
/// and a later rename from the pair's old name leaves them refused. And a
/// pair whose old name another rename took after the clear is refused the
/// same way, its moved file never named through that rename.
#[test]
fn a_foreign_rename_a_clear_erased_makes_the_pair_a_conflict() {
    let backlinks = [("n.md", "see [a](a.md)\n"), ("w.md", "see [[a]]\n")];

    {
        let (_config, root, workspace, _budget) = fixture();
        let mut retained = one_item_retained(root.path(), &workspace, &backlinks);
        retained.mark_released(&workspace);
        one_call(&workspace, "b.md", "c.md");
        clear(&workspace);
        assert_eq!(counts(&workspace), (2, 2));
        assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 3);

        let mut composed = compose(&workspace, retained);
        assert_eq!(rows(&composed.targets()), handed(&[]));
        assert_eq!(composed.conflicts(), named(&["b.md", "n.md", "w.md"]));
        assert_eq!(
            rewrite_pin_hooks::live_pins(&workspace),
            0,
            "a refused note kept its pin past the hand-out"
        );
    }

    {
        let (_config, root, workspace, _budget) = fixture();
        let mut retained = one_item_retained(root.path(), &workspace, &backlinks);
        retained.mark_released(&workspace);
        let mut composed = compose(&workspace, retained);
        let targets = composed.targets();
        assert_eq!(
            rows(&targets),
            handed(&[
                ("a.md", "b.md", false, true),
                ("n.md", "n.md", false, true),
                ("w.md", "w.md", false, true),
            ])
        );
        assert_eq!(composed.conflicts(), named(&[]));

        one_call(&workspace, "b.md", "c.md");
        clear(&workspace);
        assert_eq!(composed.revalidate(&workspace), Some(true));
        for target in &targets {
            assert_eq!(
                composed.path_of(target),
                None,
                "the note planned at {} was not refused",
                target.planned_at()
            );
        }
        assert_eq!(composed.conflicts(), named(&[]));
        assert_eq!(target_at(&targets, "a.md").path(), "b.md");

        plant(root.path(), &[("a.md", "# another\n")]);
        one_call(&workspace, "a.md", "z.md");
        assert_eq!(composed.revalidate(&workspace), Some(true));
        assert_eq!(composed.path_of(target_at(&targets, "n.md")), None);
        assert_eq!(composed.path_of(target_at(&targets, "a.md")), None);
    }

    {
        let (_config, root, workspace, _budget) = fixture();
        let mut retained = one_item_retained(root.path(), &workspace, &backlinks);
        retained.mark_released(&workspace);
        clear(&workspace);
        plant(root.path(), &[("a.md", "# another\n")]);
        one_call(&workspace, "a.md", "z.md");
        assert_eq!(counts(&workspace), (2, 1));

        let mut composed = compose(&workspace, retained);
        assert_eq!(rows(&composed.targets()), handed(&[]));
        assert_eq!(composed.conflicts(), named(&["b.md", "n.md", "w.md"]));
    }
}

/// A pair a clear took whose old name the log holds again, taken by a
/// rename made after the clear, is never composed: its old path is
/// uncertain, the log's own entry stays as it is, and the pair's file is no
/// moved file of the plan.
#[test]
fn a_name_another_rename_took_after_the_clear_is_never_composed() {
    let composition = composed_of(&log(&[("A", "Z")]), 1, Some(1), &[item(&[("A", "B")], 1)]);
    assert_eq!(composition.uncertain, paths(&["A"]));
    assert_eq!(composition.plan.effective, log(&[("A", "Z")]));
    assert_eq!(composition.plan.moved, log(&[]));
}

/// A pair whose record no clear followed applies as the log maps it now,
/// later renames folded in: nothing is uncertain though the log holds its
/// old path, the composed map is the log, and the moved file is at the path
/// the log gives.
#[test]
fn a_pair_the_log_still_holds_applies_as_the_log_maps_it() {
    let held = log(&[("A", "C"), ("B", "C")]);
    let composition = composed_of(&held, 0, Some(1), &[item(&[("A", "B")], 1)]);
    assert_eq!(composition.uncertain, paths(&[]));
    assert_eq!(composition.plan.effective, held);
    assert_eq!(composition.plan.moved, log(&[("C", "A")]));
}

/// The changes a clear erased are counted against a pair only where they
/// were neither the move's own records nor made before its release mark.
/// A change made before the mark leaves the pair certain; so does another
/// record of the move, counted once however many items it recorded, and so
/// does an item's own record where no release was marked. A mark above the
/// clear's count counts nothing. A change left over once the move's own
/// records are taken off makes the pair uncertain, and with it every other
/// pair the clear took; a record of the move made after the clear is not
/// taken off.
#[test]
fn fenced_and_own_changes_before_a_clear_leave_the_pair_certain() {
    // A change made before the release mark.
    let composition = composed_of(&log(&[]), 2, Some(2), &[item(&[("A", "B")], 1)]);
    assert_eq!(composition.plan.effective, log(&[("A", "B")]));
    assert_eq!(composition.uncertain, paths(&[]));

    // Another record of the move, no release marked.
    let composition = composed_of(
        &log(&[]),
        2,
        None,
        &[item(&[("A", "B")], 1), item(&[("P", "Q")], 2)],
    );
    assert_eq!(composition.plan.effective, log(&[("A", "B"), ("P", "Q")]));
    assert_eq!(composition.uncertain, paths(&[]));

    // A release mark above the clear's count.
    let composition = composed_of(&log(&[("X", "Y")]), 1, Some(2), &[item(&[("A", "B")], 1)]);
    assert_eq!(composition.plan.effective, log(&[("X", "Y"), ("A", "B")]));
    assert_eq!(composition.uncertain, paths(&[]));

    // One record of two items counts once: of the two changes after the
    // first item's record, one is left over. No other change of the log
    // followed the record of the two later items, which are uncertain with
    // the first all the same.
    let composition = composed_of(
        &log(&[]),
        3,
        None,
        &[
            item(&[("A", "B")], 1),
            item(&[("C", "D")], 3),
            item(&[("E", "F")], 3),
        ],
    );
    assert_eq!(composition.uncertain, paths(&["A", "C", "E"]));
    assert_eq!(composition.plan.effective, log(&[]));

    // An item's own record, no release marked.
    let composition = composed_of(&log(&[]), 2, None, &[item(&[("A", "B")], 2)]);
    assert_eq!(composition.plan.effective, log(&[("A", "B")]));
    assert_eq!(composition.uncertain, paths(&[]));

    // A record of the move made after the clear is not taken off.
    let composition = composed_of(
        &log(&[("C", "D")]),
        2,
        None,
        &[item(&[("A", "B")], 1), item(&[("C", "D")], 3)],
    );
    assert_eq!(composition.uncertain, paths(&["A"]));
    assert_eq!(composition.plan.effective, log(&[("C", "D")]));
    assert_eq!(composition.plan.moved, log(&[("D", "C")]));
}

/// A rename that touches neither endpoint and a clear, both before the
/// move marks its release, leave the pair certain: nothing is refused and
/// the moved file is at the path the move gave it. Only the first mark
/// samples: a second one, made after another change of the log, leaves the
/// first sample as it was.
#[test]
fn a_disjoint_rename_and_a_clear_before_the_release_leave_the_pair_certain() {
    let (_config, root, workspace, _budget) = fixture();
    plant(root.path(), &[("x.md", "# x\n")]);
    let mut retained = one_item_retained(root.path(), &workspace, &[("n.md", "see [a](a.md)\n")]);
    one_call(&workspace, "x.md", "y.md");
    clear(&workspace);
    assert_eq!(counts(&workspace), (2, 2));
    retained.mark_released(&workspace);
    assert_eq!(retained.released_at, Some(2));

    one_call(&workspace, "y.md", "y2.md");
    assert_eq!(counts(&workspace), (3, 2));
    retained.mark_released(&workspace);
    assert_eq!(
        retained.released_at,
        Some(2),
        "a second release mark replaced the first"
    );

    let mut composed = compose(&workspace, retained);
    assert_eq!(
        composed.plan().effective,
        log(&[("y.md", "y2.md"), ("a.md", "b.md")])
    );
    let targets = composed.targets();
    assert_eq!(
        rows(&targets),
        handed(&[("a.md", "b.md", false, true), ("n.md", "n.md", false, true)])
    );
    assert_eq!(composed.conflicts(), named(&[]));
    assert_eq!(
        composed.path_of(target_at(&targets, "a.md")).as_deref(),
        Some("b.md")
    );
}

/// While a record is outstanding, the log's revision odd, nothing is
/// composed: `compose` hands the prefix back whole, its item, its notes and
/// their open pins, and composes once the reservation is finished; a plan
/// composed before answers nothing to `revalidate` and keeps its map,
/// though a rename was recorded under the reservation, and composes again
/// once it is finished.
#[test]
fn an_odd_revision_composes_and_revalidates_to_nothing() {
    let (_config, root, workspace, _budget) = fixture();
    let mut retained = one_item_retained(root.path(), &workspace, &[("n.md", "see [a](a.md)\n")]);
    retained.mark_released(&workspace);
    let onward = [planned(&workspace, "b.md", "c.md")];

    let other = preview_of(&workspace, &onward);
    let Some(held) = other.stands() else {
        panic!("another move's preview did not stand");
    };
    let retained = match RewritePlan::compose(&workspace, retained) {
        Err(retained) => retained,
        Ok(_) => panic!("a prefix was composed at an odd revision"),
    };
    assert_eq!(retained.items.len(), 1);
    assert_eq!(
        noted(&retained),
        notes(&[("a.md", &[]), ("n.md", &["a.md"])])
    );
    assert_eq!(pinned_notes(&retained), 2);
    assert_eq!(retained.released_at, Some(1));
    assert!(held.finish().is_some());
    drop(other);

    let mut composed = compose(&workspace, retained);
    assert_eq!(composed.plan().effective, log(&[("a.md", "b.md")]));

    let third = preview_of(&workspace, &onward);
    let Some(held) = third.stands() else {
        panic!("a third preview did not stand");
    };
    let renamed = workspace.rename_planned(&onward[0]);
    assert!(matches!(renamed, Ok(true)), "{renamed:?}");
    let _ = workspace.record_renames(&[&onward[0]]);
    assert_eq!(composed.revalidate(&workspace), None);
    assert_eq!(
        composed.plan().effective,
        log(&[("a.md", "b.md")]),
        "a plan was composed again at an odd revision"
    );
    assert!(held.finish().is_some());
    assert_eq!(composed.revalidate(&workspace), Some(true));
    assert_eq!(
        composed.plan().effective,
        log(&[("a.md", "c.md"), ("b.md", "c.md")])
    );
}

/// `revalidate` composes again exactly where the log moved since the last
/// composition: not where nothing moved; after a one-call rename, which
/// moves the revision, and after a record made with no reservation, which
/// moves the count of changes alone, the moved file following each to its
/// new path; and never twice for one move of the log. A retained backlink
/// another rename moved is not followed: it stays at its path at planning.
#[test]
fn a_visit_recomposes_after_the_log_moved() {
    let (_config, root, workspace, _budget) = fixture();
    let mut retained = one_item_retained(root.path(), &workspace, &[("n.md", "see [a](a.md)\n")]);
    retained.mark_released(&workspace);
    let mut composed = compose(&workspace, retained);
    let targets = composed.targets();
    let moved = target_at(&targets, "a.md");
    assert_eq!(composed.revalidate(&workspace), Some(false));
    assert_eq!(composed.path_of(moved).as_deref(), Some("b.md"));

    one_call(&workspace, "b.md", "c.md");
    assert_eq!(composed.revalidate(&workspace), Some(true));
    assert_eq!(composed.path_of(moved).as_deref(), Some("c.md"));
    assert_eq!(composed.revalidate(&workspace), Some(false));

    let unreserved = revision(&workspace);
    let _ = record_rename(&workspace, "c.md", "d.md");
    assert_eq!(revision(&workspace), unreserved);
    assert_eq!(composed.revalidate(&workspace), Some(true));
    assert_eq!(composed.path_of(moved).as_deref(), Some("d.md"));
    assert_eq!(composed.revalidate(&workspace), Some(false));

    one_call(&workspace, "n.md", "n9.md");
    assert_eq!(composed.revalidate(&workspace), Some(true));
    assert_eq!(
        composed.path_of(target_at(&targets, "n.md")).as_deref(),
        Some("n.md"),
        "a retained backlink was followed through another rename"
    );
}

/// The first rename rewrites both notes on disk. Until the next rebuild the
/// graph still names `old` and `old.md` where both notes now link to `a.md`.
#[test]
fn an_uncertain_pair_refuses_backlinks_through_an_earlier_rename() {
    let (_config, root, workspace, _budget) = fixture();
    plant(
        root.path(),
        &[
            ("old.md", "# old\n"),
            ("doc.md", "see [[old]]\n"),
            ("link.md", "see [old](old.md)\n"),
            ("k.md", "# k\n"),
            ("other.md", "see [[k]]\n"),
        ],
    );
    workspace.reindex(None).unwrap();
    one_call(&workspace, "old.md", "a.md");
    assert_eq!(log_of(&workspace), log(&[("old.md", "a.md")]));
    assert_eq!(workspace.read_text("doc.md").unwrap(), "see [[./a]]\n");
    assert_eq!(workspace.read_text("link.md").unwrap(), "see [old](a.md)\n");

    let plans = [
        planned(&workspace, "a.md", "b.md"),
        planned(&workspace, "k.md", "k2.md"),
    ];
    let mut preview = preview_of(&workspace, &plans);
    let mut retained = RetainedLinks::new();
    let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[0]);
    let links = noted(&retained);
    retained.mark_released(&workspace);
    foreign_record(&workspace, "b.md", "c.md");
    clear(&workspace);

    let mut composed = compose(&workspace, retained);
    assert_eq!(composed.uncertain, paths(&["a.md"]));
    let targets = composed.targets();
    assert_eq!(composed.conflicts(), named(&["b.md", "doc.md", "link.md"]));
    assert_eq!(
        rows(&targets),
        handed(&[("other.md", "other.md", false, true)])
    );
    assert_eq!(
        links,
        notes(&[
            ("a.md", &[]),
            ("doc.md", &["a.md"]),
            ("link.md", &["a.md"]),
            ("other.md", &["k.md"]),
        ])
    );
}

/// An uncertain pair refuses the notes the graph knows to link to it, and
/// leaves a note that links only to another pair of the move to its visit,
/// at its own path. A note planning reached only as a destination of the
/// log is refused too, as is a note with an edge into the log that cannot
/// be attributed to a planned pair, even alongside a known edge.
#[test]
fn an_uncertain_pair_charges_only_the_notes_that_link_to_it() {
    let (_config, root, workspace, _budget) = fixture();
    plant(
        root.path(),
        &[
            ("a.md", "# a\n"),
            ("k.md", "# k\n"),
            ("n.md", "see [a](a.md)\n"),
            ("m.md", "see [k](k.md)\n"),
            ("mixed.md", "see [[k]] and [[o]]\n"),
            ("o.md", "# o\n"),
        ],
    );
    workspace.reindex(None).unwrap();
    let _ = record_rename(&workspace, "o.md", "d.md");
    let plans = [
        planned(&workspace, "a.md", "b.md"),
        planned(&workspace, "k.md", "k2.md"),
    ];
    let mut preview = preview_of(&workspace, &plans);
    let mut retained = RetainedLinks::new();
    let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[0]);
    retained.mark_released(&workspace);
    one_call(&workspace, "b.md", "c.md");
    clear(&workspace);
    assert_eq!(counts(&workspace), (3, 3));

    let mut composed = compose(&workspace, retained);
    let targets = composed.targets();
    assert_eq!(rows(&targets), handed(&[("m.md", "m.md", false, true)]));
    assert_eq!(
        composed.conflicts(),
        named(&["b.md", "d.md", "mixed.md", "n.md"])
    );
    assert_eq!(
        composed.path_of(target_at(&targets, "m.md")).as_deref(),
        Some("m.md")
    );
}

/// A move of two items planned within three pins, `a.md -> b.md` and
/// `k.md -> k2.md`, over four notes that link the first item, `k.md` among
/// them, with the caller's live check taking `a.md`, `k.md` and `l.md`.
/// The first item is issued and retained; the second stands and finishes
/// with nothing renamed, and is not retained. Answers the retained prefix,
/// which holds three pins: the moved file's, `k.md`'s and `n.md`'s.
fn proved_and_unproved_notes_retained(root: &Path, workspace: &Workspace) -> RetainedLinks {
    plant(
        root,
        &[
            ("a.md", "# a\n"),
            ("k.md", "see [a](a.md)\n"),
            ("l.md", "see [a](a.md)\n"),
            ("n.md", "see [a](a.md)\n"),
            ("u.md", "see [a](a.md)\n"),
        ],
    );
    workspace.reindex(None).unwrap();
    let plans = [
        planned(workspace, "a.md", "b.md"),
        planned(workspace, "k.md", "k2.md"),
    ];
    let live = |path: &str| matches!(path, "a.md" | "k.md" | "l.md");
    let mut preview = match workspace.preview_rewrite(&plans, &live, &never) {
        Ok(preview) => preview,
        Err(error) => panic!("planning failed: {error:?}"),
    };
    assert_eq!(rewrite_pin_hooks::live_pins(workspace), 3);
    let mut retained = RetainedLinks::new();
    let _ = issue_retained(workspace, &mut preview, &mut retained, &plans[0]);
    let Some(second) = preview.stands() else {
        panic!("the preview did not stand for its second item with no replan");
    };
    assert!(second.finish().is_some());
    assert_eq!(preview.retained_pins, 3);
    retained
}

/// The composed plan hands each retained note out once, with what proves
/// it: the moved file at its new path, never live, with its pin; a note the
/// caller's live check took as live, the pin planning took of it let go,
/// the file of an item that did not rename among them; a pinned note with
/// its pin. A note nothing proves is refused and named. A second hand-out
/// answers nothing, and a target this plan holds no note for has no path.
/// A moved file nothing proves is named by the path the composed map gives
/// it.
#[test]
fn the_composed_plan_hands_each_note_out_once_with_what_proves_it() {
    {
        let (_config, root, workspace, _budget) = fixture();
        plant(
            root.path(),
            &[("x.md", "# x\n"), ("y.md", "see [x](x.md)\n")],
        );
        let _three = rewrite_pin_hooks::budget(&workspace, 3);
        let mut retained = proved_and_unproved_notes_retained(root.path(), &workspace);
        retained.mark_released(&workspace);
        let mut composed = compose(&workspace, retained);
        assert_eq!(composed.conflicts(), named(&[]));

        let targets = composed.targets();
        assert_eq!(
            rows(&targets),
            handed(&[
                ("a.md", "b.md", false, true),
                ("k.md", "k.md", true, false),
                ("l.md", "l.md", true, false),
                ("n.md", "n.md", false, true),
            ])
        );
        assert_eq!(composed.conflicts(), named(&["u.md"]));
        assert_eq!(
            rewrite_pin_hooks::live_pins(&workspace),
            2,
            "the pin of a note handed out live was kept"
        );

        assert_eq!(rows(&composed.targets()), handed(&[]));
        assert_eq!(composed.conflicts(), named(&["u.md"]));

        let elsewhere = [planned(&workspace, "x.md", "x2.md")];
        let strangers = preview_of(&workspace, &elsewhere).project(&[]);
        assert_eq!(
            composed.path_of(target_at(&strangers, "y.md")),
            None,
            "a target this plan holds no note for was given a path"
        );
    }

    {
        let (_config, root, workspace, _budget) = fixture();
        let _none = rewrite_pin_hooks::budget(&workspace, 0);
        let mut retained = one_item_retained(root.path(), &workspace, &[]);
        assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 0);
        retained.mark_released(&workspace);
        one_call(&workspace, "b.md", "c.md");

        let mut composed = compose(&workspace, retained);
        assert_eq!(rows(&composed.targets()), handed(&[]));
        assert_eq!(composed.conflicts(), named(&["c.md"]));
    }
}

/// A move of one item, `a.md -> b.md`, where the graph still holds a note
/// at `b.md` that linked `a.md` and the disk no longer does: the item
/// issued and retained, the graph's stale source left as an unpinned
/// backlink planned at the moved file's destination.
fn stale_backlink_at_the_destination_retained(root: &Path, workspace: &Workspace) -> RetainedLinks {
    plant(
        root,
        &[
            ("a.md", "# a\n"),
            ("b.md", "see [a](a.md)\n"),
            ("n.md", "see [a](a.md)\n"),
        ],
    );
    workspace.reindex(None).unwrap();
    std::fs::remove_file(root.join("b.md")).unwrap();
    let plans = [planned(workspace, "a.md", "b.md")];
    let mut preview = preview_of(workspace, &plans);
    assert_eq!(
        preview.listed(),
        listing(&[
            ("a.md", "b.md", false),
            ("b.md", "b.md", false),
            ("n.md", "n.md", false),
        ])
    );
    let mut retained = RetainedLinks::new();
    let _ = issue_retained(workspace, &mut preview, &mut retained, &plans[0]);
    assert_eq!(
        noted(&retained),
        notes(&[("a.md", &[]), ("b.md", &["a.md"]), ("n.md", &["a.md"])])
    );
    retained
}

/// A retained note that is no moved file, planned at the path a retained
/// moved file was given, is dropped at the hand-out and is no conflict: the
/// moved file is the note at that path, handed out with its pin as the file
/// now there. A retained moved file is never dropped that way: one planned
/// at the path a later item's file was given is handed out at its own new
/// path, beside that later file.
#[test]
fn a_stale_backlink_at_a_moved_files_destination_is_dropped() {
    {
        let (_config, root, workspace, _budget) = fixture();
        let mut retained = stale_backlink_at_the_destination_retained(root.path(), &workspace);
        retained.mark_released(&workspace);
        let mut composed = compose(&workspace, retained);
        let targets = composed.targets();
        assert_eq!(
            rows(&targets),
            handed(&[("a.md", "b.md", false, true), ("n.md", "n.md", false, true)])
        );
        assert_eq!(composed.conflicts(), named(&[]));
        assert_eq!(
            target_at(&targets, "a.md").pin_node(),
            Some(node_at(&workspace, "b.md"))
        );
    }

    {
        let (_config, root, workspace, _budget) = fixture();
        plant(root.path(), &[("a.md", "# a\n"), ("c.md", "# c\n")]);
        let first = [planned(&workspace, "a.md", "b.md")];
        let mut preview = preview_of(&workspace, &first);
        let mut retained = RetainedLinks::new();
        let _ = issue_retained(&workspace, &mut preview, &mut retained, &first[0]);

        // Planned once the first item has freed its old name.
        let onto_the_freed_name = [planned(&workspace, "c.md", "a.md")];
        let replanned = preview.replan_suffix(&workspace, &onto_the_freed_name, &|_| false, &never);
        assert!(matches!(replanned, Ok(())), "{replanned:?}");
        assert_eq!(preview.listed(), listing(&[("c.md", "a.md", false)]));
        let _ = issue_retained(
            &workspace,
            &mut preview,
            &mut retained,
            &onto_the_freed_name[0],
        );
        retained.mark_released(&workspace);

        let mut composed = compose(&workspace, retained);
        let targets = composed.targets();
        assert_eq!(
            rows(&targets),
            handed(&[("a.md", "b.md", false, true), ("c.md", "a.md", false, true)]),
            "a moved file planned at a later item's destination was dropped"
        );
        assert_eq!(composed.conflicts(), named(&[]));
        assert_eq!(
            target_at(&targets, "a.md").pin_node(),
            Some(node_at(&workspace, "b.md"))
        );
        assert_eq!(
            target_at(&targets, "c.md").pin_node(),
            Some(node_at(&workspace, "a.md"))
        );
    }
}

/// A prefix given up whole names every retained note by its last known
/// path, sorted, each path once, the moved file by the path the move gave
/// it, and lets every pin go. A stale backlink planned at the moved file's
/// destination adds no second naming of that path.
#[test]
fn a_prefix_charged_whole_names_every_note_and_lets_every_pin_go() {
    {
        let (_config, root, workspace, _budget) = fixture();
        let _three = rewrite_pin_hooks::budget(&workspace, 3);
        let retained = proved_and_unproved_notes_retained(root.path(), &workspace);
        assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 3);
        assert_eq!(
            retained.into_conflicts(),
            named(&["b.md", "k.md", "l.md", "n.md", "u.md"])
        );
        assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 0);
    }

    {
        let (_config, root, workspace, _budget) = fixture();
        let retained = stale_backlink_at_the_destination_retained(root.path(), &workspace);
        assert_eq!(retained.into_conflicts(), named(&["b.md", "n.md"]));
    }
}

/// The link rewrite a record answered maps every entry the log held then,
/// an older rename's included; a composition made after a clear keeps none
/// of it. Once a file is made again at the older rename's old name, the
/// composed map holds the retained pair alone, and a link to that name is
/// left as it is.
#[test]
fn no_mapping_of_the_records_snapshot_comes_back() {
    let (_config, root, workspace, _budget) = fixture();
    plant(root.path(), &[("a.md", "# a\n"), ("old.md", "# old\n")]);
    workspace.reindex(None).unwrap();
    one_call(&workspace, "old.md", "mid.md");
    let plans = [planned(&workspace, "a.md", "b.md")];
    let mut preview = preview_of(&workspace, &plans);
    let mut retained = RetainedLinks::new();
    let recorded = issue_retained(&workspace, &mut preview, &mut retained, &plans[0]);
    assert_eq!(recorded.recorded_at, 2);
    assert_eq!(
        recorded.effective,
        log(&[("old.md", "mid.md"), ("a.md", "b.md")])
    );
    retained.mark_released(&workspace);
    assert_eq!(retained.released_at, Some(2));
    clear(&workspace);
    assert_eq!(counts(&workspace), (2, 2));
    plant(root.path(), &[("old.md", "# another\n")]);

    let composed = compose(&workspace, retained);
    assert_eq!(composed.plan().effective, log(&[("a.md", "b.md")]));
    assert_eq!(composed.plan().moved, log(&[("b.md", "a.md")]));
    assert_eq!(composed.plan().rewrite("n.md", "[o](old.md)\n"), None);
}

/// The retained prefix and its composed plan are owned values a thread can
/// send and share: a prefix retained on one thread is composed and visited
/// on another.
#[test]
fn the_retained_prefix_and_its_composed_plan_cross_threads() {
    fn sendable<T: Send + Sync + 'static>() {}
    sendable::<RetainedLinks>();
    sendable::<ComposedPlan>();
}

/// Where another rename brings a second file of the move to the path one
/// of its moved files has, the plan cannot tell which file is there: both
/// old paths are uncertain, neither file is visited, and the path is no
/// moved file's, so a relative link in the file there is left as it is.
#[test]
fn two_moved_files_at_one_path_are_both_uncertain() {
    let (_config, root, workspace, _budget) = fixture();
    for folder in ["z", "w", "x"] {
        std::fs::create_dir(root.path().join(folder)).unwrap();
    }
    plant(
        root.path(),
        &[("z/a.md", "# a\n"), ("w/p.md", "[s](s.md)\n")],
    );
    let plans = [
        planned(&workspace, "z/a.md", "x/b.md"),
        planned(&workspace, "w/p.md", "x/q.md"),
    ];
    let mut preview = preview_of(&workspace, &plans);
    let mut retained = RetainedLinks::new();
    let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[0]);
    let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[1]);
    retained.mark_released(&workspace);
    assert_eq!(retained.released_at, Some(2));
    let mut composed = compose(&workspace, retained);
    let targets = composed.targets();
    assert_eq!(
        rows(&targets),
        handed(&[
            ("w/p.md", "x/q.md", false, true),
            ("z/a.md", "x/b.md", false, true),
        ])
    );
    assert_eq!(composed.conflicts(), named(&[]));

    std::fs::remove_file(root.path().join("x/b.md")).unwrap();
    one_call(&workspace, "x/q.md", "x/b.md");
    let collided = log(&[
        ("z/a.md", "x/b.md"),
        ("w/p.md", "x/b.md"),
        ("x/q.md", "x/b.md"),
    ]);
    assert_eq!(log_of(&workspace), collided);
    assert_eq!(counts(&workspace), (3, 0));

    assert_eq!(composed.revalidate(&workspace), Some(true));
    for target in &targets {
        assert_eq!(
            composed.path_of(target),
            None,
            "the moved file planned at {} was given a path",
            target.planned_at()
        );
    }
    assert_eq!(composed.plan().rewrite("x/b.md", "[s](s.md)\n"), None);

    let composition = composed_of(
        &collided,
        0,
        Some(2),
        &[
            item(&[("z/a.md", "x/b.md")], 1),
            item(&[("w/p.md", "x/q.md")], 2),
        ],
    );
    assert_eq!(composition.uncertain, paths(&["w/p.md", "z/a.md"]));
    assert_eq!(composition.plan.moved, log(&[]));
    assert_eq!(composition.plan.effective, collided);
}

/// A note the graph cannot vouch for is refused whenever any pair of the
/// move is uncertain, whatever the graph says it links to. One planning
/// reached only as a destination of the log, whose link to the uncertain
/// pair the graph never indexed, is refused beside the notes the graph
/// knows to link to it, while a note the graph vouches for that links only
/// to another pair is handed out. And notes first listed by a planning
/// made after an item was retained, the suffix item's own file among them,
/// are refused once the retained item's old name is taken by another
/// rename, though the graph lists no link from them to that name. The graph
/// does vouch for a destination of the log a link edge leads from and for a
/// moved file no edge leads from: each is handed out where it links to no
/// uncertain pair, though another pair of the move is uncertain. And it
/// vouches for no note listed once an item is retained, also where that
/// item left no path behind: an empty folder, with no note and no moved
/// file.
#[test]
fn a_note_the_graph_cannot_vouch_for_is_charged_with_every_uncertain_pair() {
    {
        let (_config, root, workspace, _budget) = fixture();
        plant(
            root.path(),
            &[
                ("a.md", "# a\n"),
                ("k.md", "# k\n"),
                ("n.md", "see [a](a.md)\n"),
                ("m.md", "see [k](k.md)\n"),
                ("o.md", "# o\n"),
            ],
        );
        workspace.reindex(None).unwrap();
        plant(root.path(), &[("o.md", "see [a](a.md)\n")]);
        let _ = record_rename(&workspace, "o.md", "d.md");
        let plans = [
            planned(&workspace, "a.md", "b.md"),
            planned(&workspace, "k.md", "k2.md"),
        ];
        let mut preview = preview_of(&workspace, &plans);
        let mut retained = RetainedLinks::new();
        let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[0]);
        assert_eq!(
            noted(&retained),
            notes(&[
                ("a.md", &[]),
                ("d.md", &[]),
                ("m.md", &["k.md"]),
                ("n.md", &["a.md"]),
            ])
        );
        retained.mark_released(&workspace);
        one_call(&workspace, "b.md", "c.md");
        clear(&workspace);

        let mut composed = compose(&workspace, retained);
        assert_eq!(composed.uncertain, paths(&["a.md"]));
        let targets = composed.targets();
        assert_eq!(composed.conflicts(), named(&["b.md", "d.md", "n.md"]));
        assert_eq!(rows(&targets), handed(&[("m.md", "m.md", false, true)]));
    }

    {
        let (_config, root, workspace, _budget) = fixture();
        plant(
            root.path(),
            &[
                ("a.md", "# a\n"),
                ("z.md", "# z\n"),
                ("n.md", "see [a](a.md)\n"),
            ],
        );
        workspace.reindex(None).unwrap();
        let plans = [
            planned(&workspace, "a.md", "b.md"),
            planned(&workspace, "z.md", "z2.md"),
        ];
        let mut preview = preview_of(&workspace, &plans);
        let mut retained = RetainedLinks::new();
        let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[0]);

        plant(root.path(), &[("v.md", "[a](a.md) [z](z.md)\n")]);
        clear(&workspace);
        assert_eq!(counts(&workspace), (1, 1));
        assert!(
            preview.stands().is_none(),
            "a preview stood after a rebuild cleared the log"
        );
        let replanned = preview.replan_suffix(&workspace, &plans[1..], &|_| false, &never);
        assert!(matches!(replanned, Ok(())), "{replanned:?}");
        assert_eq!(
            preview.listed(),
            listing(&[("v.md", "v.md", false), ("z.md", "z2.md", false)])
        );
        let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[1]);
        retained.mark_released(&workspace);
        assert_eq!(retained.released_at, Some(2));

        plant(root.path(), &[("a.md", "# another\n")]);
        one_call(&workspace, "a.md", "q.md");
        assert_eq!(counts(&workspace), (3, 1));
        assert_eq!(
            log_of(&workspace),
            log(&[("z.md", "z2.md"), ("a.md", "q.md")])
        );

        let mut composed = compose(&workspace, retained);
        assert_eq!(composed.uncertain, paths(&["a.md"]));
        assert_eq!(rows(&composed.targets()), handed(&[]));
        assert_eq!(
            composed.conflicts(),
            named(&["b.md", "n.md", "v.md", "z2.md"])
        );
    }

    {
        let (_config, root, workspace, _budget) = fixture();
        plant(
            root.path(),
            &[
                ("a.md", "# a\n"),
                ("z.md", "# z\n"),
                ("k.md", "# k\n"),
                ("o.md", "see [k](k.md)\n"),
            ],
        );
        workspace.reindex(None).unwrap();
        let _ = record_rename(&workspace, "o.md", "d.md");
        let plans = [
            planned(&workspace, "a.md", "b.md"),
            planned(&workspace, "z.md", "z2.md"),
            planned(&workspace, "k.md", "k2.md"),
        ];
        let mut preview = preview_of(&workspace, &plans);
        let mut retained = RetainedLinks::new();
        let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[0]);
        clear(&workspace);
        assert_eq!(counts(&workspace), (2, 2));

        // The second item is recorded after the clear with no reservation,
        // so that no planning lists its file again: the log still holds
        // its pair, and its note is the first planning's.
        let renamed = workspace.rename_planned(&plans[1]);
        assert!(matches!(renamed, Ok(true)), "{renamed:?}");
        let recorded = workspace.record_renames(&[&plans[1]]);
        assert!(
            preview.retain(&mut retained, &plans[1], &recorded),
            "the second item was not retained"
        );
        assert_eq!(
            noted(&retained),
            notes(&[("a.md", &[]), ("d.md", &["k.md"]), ("z.md", &[])])
        );
        retained.mark_released(&workspace);
        plant(root.path(), &[("a.md", "# another\n")]);
        one_call(&workspace, "a.md", "q.md");
        assert_eq!(counts(&workspace), (4, 2));

        let mut composed = compose(&workspace, retained);
        assert_eq!(composed.uncertain, paths(&["a.md"]));
        let targets = composed.targets();
        assert_eq!(
            rows(&targets),
            handed(&[
                ("d.md", "d.md", false, true),
                ("z.md", "z2.md", false, true)
            ])
        );
        assert_eq!(composed.conflicts(), named(&["b.md"]));
    }

    {
        let (_config, root, workspace, _budget) = fixture();
        std::fs::create_dir(root.path().join("f")).unwrap();
        plant(root.path(), &[("y.md", "# y\n"), ("k.md", "# k\n")]);
        workspace.reindex(None).unwrap();
        let plans = [
            planned(&workspace, "f", "g"),
            planned(&workspace, "y.md", "y2.md"),
            planned(&workspace, "k.md", "k2.md"),
        ];
        let mut preview = preview_of(&workspace, &plans);
        let mut retained = RetainedLinks::new();
        let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[0]);
        assert_eq!(noted(&retained), notes(&[]));
        assert_eq!(preview.retained_pins, 0);
        assert_eq!(
            preview.retained_paths,
            Some(std::collections::HashSet::new()),
            "the empty folder left a path behind"
        );

        plant(root.path(), &[("v.md", "see [k](k.md)\n")]);
        clear(&workspace);
        assert!(
            preview.stands().is_none(),
            "a preview stood after a rebuild cleared the log"
        );
        let replanned = preview.replan_suffix(&workspace, &plans[1..], &|_| false, &never);
        assert!(matches!(replanned, Ok(())), "{replanned:?}");
        let vouched: Vec<(&str, bool)> = preview
            .candidates
            .iter()
            .map(|candidate| (candidate.now.as_str(), candidate.vouched))
            .collect();
        assert_eq!(
            vouched,
            [("k.md", false), ("v.md", false), ("y.md", false)],
            "a planning made once an item was retained vouched for a note"
        );
        let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[1]);
        retained.mark_released(&workspace);

        // Another folder takes the retained folder's old name and is
        // renamed from it.
        std::fs::create_dir(root.path().join("f")).unwrap();
        one_call(&workspace, "f", "h");
        assert_eq!(counts(&workspace), (3, 1));

        let mut composed = compose(&workspace, retained);
        assert_eq!(composed.uncertain, paths(&["f"]));
        assert_eq!(rows(&composed.targets()), handed(&[]));
        assert_eq!(composed.conflicts(), named(&["v.md", "y2.md"]));
    }
}

/// An item of the replanned suffix joins the prefix with the capture the
/// move already holds of its file: where that file left with an earlier
/// item as a backlink, the replan lists it no more, though the suffix moves
/// it, and takes a pin only of the one new candidate. Retained in its turn,
/// the item brings that candidate alone, and the composed plan hands the
/// item's file out at its new path with the pin the first planning took,
/// which is the file now there, and rewrites it as a moved file.
#[test]
fn a_replanned_suffix_item_joins_the_prefix_with_its_first_capture() {
    let (_config, root, workspace, _budget) = fixture();
    plant(
        root.path(),
        &[
            ("a.md", "# a\n"),
            ("z.md", "see [a](a.md)\n"),
            ("n.md", "see [a](a.md)\n"),
            ("x.md", "# x\n"),
        ],
    );
    workspace.reindex(None).unwrap();
    let _four = rewrite_pin_hooks::budget(&workspace, 4);
    let plans = [
        planned(&workspace, "a.md", "a2.md"),
        planned(&workspace, "z.md", "z2.md"),
    ];
    let mut preview = preview_of(&workspace, &plans);
    assert_eq!(
        preview.listed(),
        listing(&[
            ("a.md", "a2.md", false),
            ("n.md", "n.md", false),
            ("z.md", "z2.md", false),
        ])
    );
    assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 3);
    let mut retained = RetainedLinks::new();
    let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[0]);
    assert_eq!(preview.listed(), listing(&[]));
    assert_eq!(preview.retained_pins, 3);

    foreign_record(&workspace, "x.md", "y.md");
    assert!(
        preview.stands().is_none(),
        "a preview stood after another move's record changed the log"
    );
    let replanned = preview.replan_suffix(&workspace, &plans[1..], &|_| false, &never);
    assert!(matches!(replanned, Ok(())), "{replanned:?}");
    assert_eq!(preview.listed(), listing(&[("y.md", "y.md", false)]));
    assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 4);

    let _ = issue_retained(&workspace, &mut preview, &mut retained, &plans[1]);
    assert_eq!(preview.listed(), listing(&[]));
    assert_eq!(preview.retained_pins, 4);
    assert_eq!(
        noted(&retained),
        notes(&[
            ("a.md", &[]),
            ("n.md", &["a.md"]),
            ("y.md", &[]),
            ("z.md", &["a.md"]),
        ])
    );

    retained.mark_released(&workspace);
    let mut composed = compose(&workspace, retained);
    let targets = composed.targets();
    assert_eq!(
        rows(&targets),
        handed(&[
            ("a.md", "a2.md", false, true),
            ("n.md", "n.md", false, true),
            ("y.md", "y.md", false, true),
            ("z.md", "z2.md", false, true),
        ])
    );
    assert_eq!(
        target_at(&targets, "z.md").pin_node(),
        Some(node_at(&workspace, "z2.md")),
        "the suffix item's file was not handed out with the pin of the file at its new path"
    );
    assert_eq!(composed.conflicts(), named(&[]));
    assert_eq!(rewrite_pin_hooks::live_pins(&workspace), 4);
    assert_eq!(
        composed.plan().moved,
        log(&[("a2.md", "a.md"), ("z2.md", "z.md")])
    );
    assert_eq!(
        composed.plan().rewrite("z2.md", "[a](a.md)\n").as_deref(),
        Some("[a](a2.md)\n")
    );
}

/// The pairs a clear took are certain together or not at all. Two pairs of
/// the move that moved one file on, `a.md -> b.md` then `b.md -> c.md`, a
/// clear, and another file renamed from the middle name: the later pair is
/// uncertain, since the log holds its old name again, and the earlier one
/// with it, which closed onto that name. Every note that links either old
/// path is refused, a note that links another pair is handed out, and
/// nothing of the two pairs is in the composed map: a link to the first
/// old path is left as it is, never sent to the other file.
#[test]
fn a_chain_of_the_moves_pairs_with_its_middle_name_retaken_is_uncertain_whole() {
    let (_config, _root, workspace, _budget) = fixture();
    set_log(&workspace, &[("b.md", "z.md")], 3, 2);
    let retained = prefix(
        vec![item(&[("a.md", "b.md")], 1), item(&[("b.md", "c.md")], 2)],
        2,
        &[
            ("m.md", &["b.md"]),
            ("n.md", &["a.md"]),
            ("u.md", &["k.md"]),
        ],
    );

    let mut composed = compose(&workspace, retained);
    assert_eq!(composed.uncertain, paths(&["a.md", "b.md"]));
    assert_eq!(composed.plan().effective, log(&[("b.md", "z.md")]));
    assert_eq!(composed.plan().moved, log(&[]));
    assert_eq!(
        rows(&composed.targets()),
        handed(&[("u.md", "u.md", true, false)])
    );
    assert_eq!(composed.conflicts(), named(&["m.md", "n.md"]));
    assert_eq!(composed.plan().rewrite("n.md", "[a](a.md)\n"), None);
}

/// A pair of the move onto the name an earlier pair freed, `a.md -> b.md`
/// then `c.md -> a.md`, a clear, and the file at that name replaced and
/// renamed from it: the earlier pair is uncertain, since the log holds its
/// old name again, and the later one with it, which was closed after it and
/// would follow the log from that name to the other file. Every note that
/// links either old path is refused, and a link to the later pair's old
/// path is left as it is.
#[test]
fn a_pair_onto_an_uncertain_pairs_freed_name_is_uncertain_with_it() {
    let (_config, _root, workspace, _budget) = fixture();
    set_log(&workspace, &[("a.md", "z.md")], 3, 2);
    let retained = prefix(
        vec![item(&[("a.md", "b.md")], 1), item(&[("c.md", "a.md")], 2)],
        2,
        &[
            ("m.md", &["c.md"]),
            ("n.md", &["a.md"]),
            ("u.md", &["k.md"]),
        ],
    );

    let mut composed = compose(&workspace, retained);
    assert_eq!(composed.uncertain, paths(&["a.md", "c.md"]));
    assert_eq!(composed.plan().effective, log(&[("a.md", "z.md")]));
    assert_eq!(composed.plan().moved, log(&[]));
    assert_eq!(
        rows(&composed.targets()),
        handed(&[("u.md", "u.md", true, false)])
    );
    assert_eq!(composed.conflicts(), named(&["m.md", "n.md"]));
    assert_eq!(composed.plan().rewrite("m.md", "[c](c.md)\n"), None);
}

/// Two files of the move at one path make every pair a clear took
/// uncertain, not the two files' first old paths alone. One file moved
/// twice, `a.md -> b.md` then `b.md -> c.md`, another once, `p.md -> q.md`;
/// after a clear the first is gone and the second is renamed onto its path.
/// The middle name `b.md` is uncertain with the two first old paths: a note
/// that links it is refused, and a link to it is left as it is, never sent
/// to the path the other file has.
#[test]
fn two_files_at_one_path_make_every_cleared_pair_uncertain() {
    let (_config, _root, workspace, _budget) = fixture();
    set_log(&workspace, &[("q.md", "c.md")], 4, 3);
    let retained = prefix(
        vec![
            item(&[("a.md", "b.md")], 1),
            item(&[("b.md", "c.md")], 2),
            item(&[("p.md", "q.md")], 3),
        ],
        3,
        &[
            ("n.md", &["b.md"]),
            ("o.md", &["a.md"]),
            ("r.md", &["p.md"]),
            ("u.md", &["k.md"]),
        ],
    );

    let mut composed = compose(&workspace, retained);
    assert_eq!(composed.uncertain, paths(&["a.md", "b.md", "p.md"]));
    assert_eq!(composed.plan().effective, log(&[("q.md", "c.md")]));
    assert_eq!(composed.plan().moved, log(&[]));
    assert_eq!(
        rows(&composed.targets()),
        handed(&[("u.md", "u.md", true, false)])
    );
    assert_eq!(composed.conflicts(), named(&["n.md", "o.md", "r.md"]));
    assert_eq!(
        composed
            .plan()
            .rewrite("n.md", "[b](b.md) [a](a.md) [p](p.md)\n"),
        None
    );
}

#[test]
fn an_outstanding_rename_blocks_composition_even_without_retained_notes() {
    let (_config, root, workspace, _budget) = fixture();
    plant(root.path(), &[("a.md", "a\n")]);
    let plans = [planned(&workspace, "a.md", "b.md")];
    let preview = preview_of(&workspace, &plans);
    let held = preview.stands().unwrap();
    let links = RewritePlan::compose(&workspace, RetainedLinks::new()).unwrap_err();
    assert!(held.finish().is_some());
    assert!(RewritePlan::compose(&workspace, links).is_ok());
}

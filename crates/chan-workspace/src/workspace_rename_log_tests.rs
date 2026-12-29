//! Tests of the rename log's revision across a move that issues its items
//! one at a time: a reservation finished or dropped, the revision a preview
//! expects, and the planning again of what is left of the move.

use super::super::{rewrite_pin_hooks, RenamePlan, RewritePlan, RewritePreview, Workspace};
use crate::error::ChanError;
use crate::library::Library;
use std::cell::Cell;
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

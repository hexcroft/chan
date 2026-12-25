//! A draft lifecycle tried from memory alone never takes back a lifetime
//! chan retired and never takes a name from the draft that has it: the
//! stale caller hears `StaleDraft` and the live draft's pins stay open.

use std::path::PathBuf;
use std::sync::Arc;

use tempfile::TempDir;

use super::Workspace;
use crate::error::{ChanError, Result};
use crate::library::Library;
use crate::DraftLifecycle;

/// A well-formed lifetime ID that no draft has.
const NEVER: &str = "v1:0000000000000000000000000000000000000000000000000000000000000000";

fn fixture() -> (TempDir, TempDir, Arc<Workspace>) {
    let config = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let library = Library::open_at(config.path().join("config.toml")).unwrap();
    library.register_workspace(root.path()).unwrap();
    let workspace = library.open_workspace(root.path()).unwrap();
    (config, root, workspace)
}

fn draft_dir(workspace: &Workspace, name: &str) -> PathBuf {
    workspace.drafts_dir().join(name)
}

/// What a try answered, for an assertion's message.
fn told(tried: &Result<Option<DraftLifecycle>>) -> String {
    match tried {
        Ok(Some(_)) => "a lifecycle".to_string(),
        Ok(None) => "none".to_string(),
        Err(error) => format!("{error:?}"),
    }
}

fn is_stale<T>(result: &Result<T>) -> bool {
    matches!(result, Err(ChanError::StaleDraft { .. }))
}

/// Discard the draft `name` of the lifetime `id` as the server does: under
/// its lifecycle, retired once the draft is gone.
fn discard_retired(workspace: &Arc<Workspace>, name: &str, id: &str) {
    let mut lifecycle = workspace.begin_draft_lifecycle(name, id).unwrap();
    workspace.discard_draft(name).unwrap();
    lifecycle.retire();
}

/// Put the draft `from` at the name `to` behind chan's back, as a person or
/// another program would: `to` is removed and `from` renamed onto it.
fn replace_outside_chan(workspace: &Workspace, from: &str, to: &str) {
    std::fs::remove_dir_all(draft_dir(workspace, to)).unwrap();
    std::fs::rename(draft_dir(workspace, from), draft_dir(workspace, to)).unwrap();
}

/// A lifetime retired by a discard, its name taken by a new draft that was
/// pinned and let go, is stale to a try, and the new draft's pins stay open.
#[test]
fn a_retired_lifetime_tried_after_its_name_was_reused_and_pinned_is_stale() {
    let (_config, _root, workspace) = fixture();
    let first = workspace
        .create_draft("untitled", "draft.md", "# one\n")
        .unwrap();
    discard_retired(&workspace, "untitled", &first);
    let second = workspace
        .create_draft("untitled", "draft.md", "# two\n")
        .unwrap();
    drop(workspace.pin_draft("untitled", &second).unwrap());

    let tried = workspace.try_begin_draft_lifecycle("untitled", &first);
    assert!(is_stale(&tried), "the retired lifetime: {}", told(&tried));
    let pinned = workspace.pin_draft("untitled", &second);
    assert!(pinned.is_ok(), "the live draft's pin: {:?}", pinned.err());
}

/// A lifetime retired by a discard stays stale once a second draft of the
/// name is retired too, and a third draft that takes the name meanwhile can
/// be pinned.
#[test]
fn a_retired_lifetime_tried_after_its_successor_retired_too_is_stale() {
    let (_config, _root, workspace) = fixture();
    let first = workspace
        .create_draft("untitled", "draft.md", "# one\n")
        .unwrap();
    discard_retired(&workspace, "untitled", &first);
    let second = workspace
        .create_draft("untitled", "draft.md", "# two\n")
        .unwrap();
    drop(workspace.pin_draft("untitled", &second).unwrap());
    discard_retired(&workspace, "untitled", &second);

    let tried = workspace.try_begin_draft_lifecycle("untitled", &first);
    assert!(is_stale(&tried), "the retired lifetime: {}", told(&tried));
    let third = workspace
        .create_draft("untitled", "draft.md", "# three\n")
        .unwrap();
    let pinned = workspace.pin_draft("untitled", &third);
    assert!(pinned.is_ok(), "the live draft's pin: {:?}", pinned.err());
}

/// A try for a lifetime the draft does not have, while the draft is idle,
/// is stale and leaves the draft's gate alone: its pins stay open.
#[test]
fn a_try_for_another_lifetime_while_the_draft_is_idle_is_stale_and_keeps_its_pins_open() {
    let (_config, _root, workspace) = fixture();
    let live = workspace.create_draft("a", "draft.md", "# a\n").unwrap();
    drop(workspace.pin_draft("a", &live).unwrap());

    let tried = workspace.try_begin_draft_lifecycle("a", NEVER);
    assert!(is_stale(&tried), "another lifetime: {}", told(&tried));
    let pinned = workspace.pin_draft("a", &live);
    assert!(pinned.is_ok(), "the live draft's pin: {:?}", pinned.err());
}

/// Once a draft is created, a try for a lifetime its name never had is
/// stale, also before anything pinned the draft, and the draft's pins stay
/// open.
#[test]
fn a_try_for_a_lifetime_the_name_never_had_is_stale_once_the_draft_is_created() {
    let (_config, _root, workspace) = fixture();
    let live = workspace.create_draft("a", "draft.md", "# a\n").unwrap();

    let tried = workspace.try_begin_draft_lifecycle("a", NEVER);
    assert!(is_stale(&tried), "another lifetime: {}", told(&tried));
    let pinned = workspace.pin_draft("a", &live);
    assert!(pinned.is_ok(), "the live draft's pin: {:?}", pinned.err());
}

/// A draft replaced outside chan, once `draft_id` reads the new marker, is
/// the new lifetime to a try: the old one is stale and the new one takes the
/// lifecycle. The old lifetime is tried first, as the earlier code took the
/// new one by evicting the old idle gate and then refused the old one
/// against the new closing gate.
#[test]
fn a_draft_replaced_outside_chan_and_read_by_draft_id_refuses_its_old_lifetime() {
    let (_config, _root, workspace) = fixture();
    let old = workspace.create_draft("a", "draft.md", "# old\n").unwrap();
    drop(workspace.pin_draft("a", &old).unwrap());
    let new = workspace.create_draft("b", "draft.md", "# new\n").unwrap();
    replace_outside_chan(&workspace, "b", "a");
    assert_eq!(workspace.draft_id("a").unwrap(), new);

    let stale = workspace.try_begin_draft_lifecycle("a", &old);
    assert!(is_stale(&stale), "the replaced lifetime: {}", told(&stale));
    let tried = workspace.try_begin_draft_lifecycle("a", &new);
    assert!(
        matches!(tried, Ok(Some(_))),
        "the lifetime on disk: {}",
        told(&tried)
    );
}

/// A draft replaced outside chan, once a promotion's plan reads the new
/// marker, is the new lifetime to a try. The old lifetime is tried first,
/// for the reason the `draft_id` case gives.
#[test]
fn a_draft_replaced_outside_chan_and_read_by_a_promotion_plan_refuses_its_old_lifetime() {
    let (_config, _root, workspace) = fixture();
    let old = workspace.create_draft("a", "draft.md", "# old\n").unwrap();
    drop(workspace.pin_draft("a", &old).unwrap());
    let new = workspace.create_draft("b", "draft.md", "# new\n").unwrap();
    replace_outside_chan(&workspace, "b", "a");
    let plan = workspace.plan_promotion("a", &new, "promoted.md").unwrap();
    drop(plan);

    let stale = workspace.try_begin_draft_lifecycle("a", &old);
    assert!(is_stale(&stale), "the replaced lifetime: {}", told(&stale));
    let tried = workspace.try_begin_draft_lifecycle("a", &new);
    assert!(
        matches!(tried, Ok(Some(_))),
        "the lifetime on disk: {}",
        told(&tried)
    );
}

/// A promotion made without a lifecycle retires its draft's lifetime: a try
/// for it is stale at once and after a new draft takes the name, whose pins
/// stay open.
#[test]
fn a_promotion_without_a_lifecycle_leaves_its_lifetime_stale_after_the_name_is_reused() {
    let (_config, _root, workspace) = fixture();
    let promoted = workspace
        .create_draft("untitled", "draft.md", "# promoted\n")
        .unwrap();
    workspace.promote_draft("untitled", "promoted.md").unwrap();

    let tried = workspace.try_begin_draft_lifecycle("untitled", &promoted);
    assert!(is_stale(&tried), "once promoted: {}", told(&tried));
    drop(tried);
    let next = workspace
        .create_draft("untitled", "draft.md", "# next\n")
        .unwrap();
    drop(workspace.pin_draft("untitled", &next).unwrap());
    let tried = workspace.try_begin_draft_lifecycle("untitled", &promoted);
    assert!(
        is_stale(&tried),
        "once the name is reused: {}",
        told(&tried)
    );
    let pinned = workspace.pin_draft("untitled", &next);
    assert!(pinned.is_ok(), "the live draft's pin: {:?}", pinned.err());
}

/// A discard made without a lifecycle retires the draft's lifetime: a try
/// for it is stale, and a new draft at the name can be pinned.
#[test]
fn a_discard_without_a_lifecycle_leaves_its_lifetime_stale() {
    let (_config, _root, workspace) = fixture();
    let discarded = workspace.create_draft("a", "draft.md", "# a\n").unwrap();
    drop(workspace.pin_draft("a", &discarded).unwrap());
    workspace.discard_draft("a").unwrap();

    let tried = workspace.try_begin_draft_lifecycle("a", &discarded);
    assert!(is_stale(&tried), "once discarded: {}", told(&tried));
    drop(tried);
    let next = workspace.create_draft("a", "draft.md", "# next\n").unwrap();
    let pinned = workspace.pin_draft("a", &next);
    assert!(pinned.is_ok(), "the live draft's pin: {:?}", pinned.err());
}

/// A broken draft whose name had a broken draft discarded before is
/// discarded too.
#[test]
fn a_second_broken_draft_at_a_name_is_discarded_as_the_first_was() {
    let (_config, _root, workspace) = fixture();
    for round in ["first", "second"] {
        workspace.create_draft_dir("b").unwrap();
        std::fs::remove_file(draft_dir(&workspace, "b").join(".chan-draft-id")).unwrap();
        let discarded = workspace.discard_broken_draft("b");
        assert!(
            discarded.is_ok(),
            "the {round} broken discard: {:?}",
            discarded.err()
        );
        assert!(!draft_dir(&workspace, "b").exists(), "{round}");
    }
}

/// A draft created where one vanished outside chan takes its lifecycle at
/// once: the vanished draft's idle gate gives way to the created lifetime.
#[test]
fn a_draft_created_where_one_vanished_outside_chan_takes_its_lifecycle_at_once() {
    let (_config, _root, workspace) = fixture();
    let vanished = workspace.create_draft("a", "draft.md", "# a\n").unwrap();
    drop(workspace.pin_draft("a", &vanished).unwrap());
    std::fs::remove_dir_all(draft_dir(&workspace, "a")).unwrap();

    let created = workspace.create_draft("a", "draft.md", "# b\n").unwrap();
    let tried = workspace.try_begin_draft_lifecycle("a", &created);
    assert!(
        matches!(tried, Ok(Some(_))),
        "the created lifetime: {}",
        told(&tried)
    );
}

/// A draft directory created where a draft vanished outside chan takes its
/// lifecycle at once, by the ID in the marker it was given.
#[test]
fn a_draft_directory_created_where_one_vanished_outside_chan_takes_its_lifecycle_at_once() {
    let (_config, _root, workspace) = fixture();
    let vanished = workspace.create_draft("a", "draft.md", "# a\n").unwrap();
    drop(workspace.pin_draft("a", &vanished).unwrap());
    std::fs::remove_dir_all(draft_dir(&workspace, "a")).unwrap();

    let created = workspace.create_draft_dir("a").unwrap();
    let marker = std::fs::read_to_string(created.abs.join(".chan-draft-id")).unwrap();
    let tried = workspace.try_begin_draft_lifecycle("a", marker.trim_end());
    assert!(
        matches!(tried, Ok(Some(_))),
        "the created lifetime: {}",
        told(&tried)
    );
}

/// A recovered text kept where a draft vanished outside chan takes its
/// lifecycle at once once the keep is proven.
#[test]
fn a_proven_keep_where_a_draft_vanished_outside_chan_takes_its_lifecycle_at_once() {
    let (_config, _root, workspace) = fixture();
    let vanished = workspace.create_draft("a", "draft.md", "# a\n").unwrap();
    drop(workspace.pin_draft("a", &vanished).unwrap());
    std::fs::remove_dir_all(draft_dir(&workspace, "a")).unwrap();

    let kept = workspace
        .keep_recovered_draft("a", "draft.md", "# kept\n")
        .unwrap();
    let crate::RecoveredDraft::Proven { id } = kept else {
        panic!("the keep is not proven: {kept:?}");
    };
    let tried = workspace.try_begin_draft_lifecycle("a", &id);
    assert!(
        matches!(tried, Ok(Some(_))),
        "the kept lifetime: {}",
        told(&tried)
    );
}

/// A lifetime check of a draft whose name is a link is stale, also when the
/// link leads to a draft holding that very lifetime.
#[cfg(unix)]
#[test]
fn a_lifetime_check_of_a_name_that_is_a_link_is_stale_wherever_it_leads() {
    let (_config, _root, workspace) = fixture();
    let id = workspace.create_draft("a", "draft.md", "# a\n").unwrap();
    let elsewhere = workspace.drafts_dir().with_file_name("linked-draft");
    std::fs::rename(draft_dir(&workspace, "a"), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, draft_dir(&workspace, "a")).unwrap();

    let checked = crate::drafts::ensure_lifetime(workspace.drafts_dir(), "a", &id);
    assert!(is_stale(&checked), "{checked:?}");
}

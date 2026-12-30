//! Drive the real coordinator through the HTTP route. Each witness is
//! scoped to one fixture so unrelated tests can run in parallel.

use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use chan_workspace::move_hooks;
use chan_workspace::workspace::rewrite_pin_hooks::live_pins;
use chan_workspace::MoveLeg;

use super::super::doc_divert_tests::{divert_app, http};
use super::super::text_safety_tests::at_move_seam;
use super::*;

const TRANSFER: &str = r#"{"op":"move","sources":["x.md","y.md"],"dest_dir":"shelf"}"#;
const ORIGINAL: &str = "see [x](x.md) and [y](y.md)\n";

#[derive(Default, Debug)]
struct Witness {
    dispatch: Vec<(String, Option<MoveLeg>, bool)>,
    replans: Vec<Vec<String>>,
    conflicts: Vec<String>,
}

static OBSERVED: LazyLock<Mutex<std::collections::HashMap<PathBuf, Witness>>> =
    LazyLock::new(Default::default);

pub(super) fn dispatched(ws: &Workspace, plan: &RenamePlan, leg: Option<MoveLeg>, moved: bool) {
    if let Some(witness) = OBSERVED.lock().unwrap().get_mut(ws.root()) {
        witness
            .dispatch
            .push((plan.from_path().to_owned(), leg, moved));
    }
}

pub(super) fn replanning(ws: &Workspace, suffix: &[RenamePlan]) {
    if let Some(witness) = OBSERVED.lock().unwrap().get_mut(ws.root()) {
        witness.replans.push(
            suffix
                .iter()
                .map(|plan| plan.from_path().to_owned())
                .collect(),
        );
    }
}

pub(super) fn conflicts(ws: &Workspace, paths: &[String]) {
    if let Some(witness) = OBSERVED.lock().unwrap().get_mut(ws.root()) {
        witness.conflicts = paths.to_vec();
    }
}

fn plant(ws: &Workspace) {
    ws.create_dir("shelf").unwrap();
    for (path, text) in [
        ("keep.md", "keep\n"),
        ("x.md", "see [keep](keep.md)\n"),
        ("y.md", "y\n"),
        ("index.md", ORIGINAL),
    ] {
        ws.write_text(path, text).unwrap();
        ws.index_file(path).unwrap();
    }
    OBSERVED
        .lock()
        .unwrap()
        .insert(ws.root().to_owned(), Witness::default());
}

fn check(ws: &Workspace, expected: &[(&str, Option<MoveLeg>)]) -> Witness {
    let witness = OBSERVED.lock().unwrap().remove(ws.root()).unwrap();
    for (index, &(path, leg)) in expected.iter().enumerate() {
        assert_eq!(
            witness.dispatch.get(index),
            Some(&(path.to_owned(), leg, true)),
            "dispatch of {path}"
        );
    }
    assert_eq!(witness.dispatch.len(), expected.len(), "{witness:?}");
    assert_eq!(live_pins(ws), 0);
    witness
}

fn rewritten(ws: &Workspace) {
    assert_eq!(
        ws.read_text("index.md").unwrap(),
        "see [x](shelf/x.md) and [y](shelf/y.md)\n"
    );
    assert_eq!(
        ws.read_text("shelf/x.md").unwrap(),
        "see [keep](../keep.md)\n"
    );
}

fn rename(ws: &Workspace, from: &str, to: &str) {
    let plan = ws.plan_rename(from, to, None, &|| false).unwrap();
    assert!(ws.rename_planned(&plan).unwrap());
    let _ = ws.record_renames(&[&plan]);
}

const BOTH: &[(&str, Option<MoveLeg>)] = &[
    ("x.md", Some(MoveLeg::Native)),
    ("y.md", Some(MoveLeg::Native)),
];

#[tokio::test]
async fn two_stable_items_rewrite_both_backlinks_without_a_replan() {
    let (_cfg, _root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    plant(&ws);
    let (status, body) = http(&state, "POST", "/api/fs/transfer", TRANSFER).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let witness = check(&ws, BOTH);
    assert!(witness.replans.is_empty(), "{witness:?}");
    rewritten(&ws);
}

#[tokio::test]
async fn mixed_dispatch_composes_backlinks_and_moved_relative_links() {
    let (_cfg, _root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    let _fallback = move_hooks::force_class(ws.root(), Some("y.md"), MoveArm::Fallback);
    plant(&ws);
    let (status, body) = http(&state, "POST", "/api/fs/transfer", TRANSFER).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    check(&ws, &[BOTH[0], ("y.md", None)]);
    rewritten(&ws);
}

#[tokio::test]
async fn a_disjoint_rename_and_clear_before_release_replan_only_the_suffix() {
    let (_cfg, _root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    plant(&ws);
    ws.write_text("other.md", "other\n").unwrap();
    let (at, release) = move_settle_hold::hold(ws.root(), "x.md");
    let transfer =
        tokio::spawn(async move { http(&state, "POST", "/api/fs/transfer", TRANSFER).await });
    tokio::time::timeout(Duration::from_secs(5), at)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(live_pins(&ws), 0);
    rename(&ws, "other.md", "elsewhere.md");
    ws.reindex(None).unwrap();
    release.send(()).unwrap();
    let (status, body) = transfer.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let witness = check(&ws, BOTH);
    assert_eq!(witness.replans, [vec!["y.md"]]);
    rewritten(&ws);
}

#[tokio::test]
async fn an_onward_rename_and_clear_after_release_leave_the_backlink_untouched() {
    let (_cfg, _root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    plant(&ws);
    let (at, release) = move_settle_hold::hold(ws.root(), "");
    let transfer =
        tokio::spawn(async move { http(&state, "POST", "/api/fs/transfer", TRANSFER).await });
    tokio::time::timeout(Duration::from_secs(5), at)
        .await
        .unwrap()
        .unwrap();
    rename(&ws, "shelf/x.md", "elsewhere.md");
    ws.reindex(None).unwrap();
    release.send(()).unwrap();
    let (status, body) = transfer.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    check(&ws, BOTH);
    assert_eq!(ws.read_text("index.md").unwrap(), ORIGINAL, "{body}");
}

#[tokio::test]
async fn a_refused_suffix_still_rewrites_the_first_items_backlinks() {
    let (_cfg, _root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    plant(&ws);
    let (at, release) = move_settle_hold::hold(ws.root(), "x.md");
    let transfer =
        tokio::spawn(async move { http(&state, "POST", "/api/fs/transfer", TRANSFER).await });
    tokio::time::timeout(Duration::from_secs(5), at)
        .await
        .unwrap()
        .unwrap();
    ws.write_text("shelf/y.md", "foreign\n").unwrap();
    release.send(()).unwrap();
    let (status, body) = transfer.await.unwrap();
    assert!(!status.is_success(), "{body}");
    check(&ws, &BOTH[..1]);
    assert_eq!(
        ws.read_text("index.md").unwrap(),
        "see [x](shelf/x.md) and [y](y.md)\n"
    );
    assert_eq!(ws.read_text("shelf/y.md").unwrap(), "foreign\n");
    assert_eq!(ws.read_text("y.md").unwrap(), "y\n");
}

#[tokio::test]
async fn a_cleared_move_projects_forward_without_redirecting_the_new_occupant() {
    let (_cfg, _root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    plant(&ws);
    ws.write_text("new.md", "second occupant\n").unwrap();
    ws.write_text("index.md", "[x](x.md) [new](new.md)\n")
        .unwrap();
    ws.index_file("index.md").unwrap();
    let (at, release) = move_settle_hold::hold(ws.root(), "");
    let transfer =
        tokio::spawn(async move { http(&state, "POST", "/api/fs/transfer", TRANSFER).await });
    tokio::time::timeout(Duration::from_secs(5), at)
        .await
        .unwrap()
        .unwrap();
    ws.reindex(None).unwrap();
    rename(&ws, "new.md", "x.md");
    rename(&ws, "shelf/x.md", "shelf/final.md");
    release.send(()).unwrap();
    let (status, body) = transfer.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    check(&ws, BOTH);
    assert_eq!(
        ws.read_text("index.md").unwrap(),
        "[x](shelf/final.md) [new](x.md)\n",
        "{body}"
    );
    assert_eq!(
        ws.read_text("shelf/final.md").unwrap(),
        "see [keep](../keep.md)\n"
    );
}

#[tokio::test]
async fn an_outstanding_record_after_downgrade_blocks_composition() {
    let (_cfg, _root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    plant(&ws);
    ws.write_text("other.md", "other\n").unwrap();
    let (at, release) = move_settle_hold::hold(ws.root(), "");
    let first = state.clone();
    let transfer =
        tokio::spawn(async move { http(&first, "POST", "/api/fs/transfer", TRANSFER).await });
    tokio::time::timeout(Duration::from_secs(5), at)
        .await
        .unwrap()
        .unwrap();
    let (entered, downgraded) = tokio::sync::oneshot::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    move_downgraded_step::set(
        ws.root(),
        "other.md",
        Box::new(move || {
            entered.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(10)).unwrap();
        }),
    );
    let foreign = tokio::spawn(async move {
        http(
            &state,
            "POST",
            "/api/move",
            r#"{"from":"other.md","to":"elsewhere.md"}"#,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), downgraded)
        .await
        .unwrap()
        .unwrap();
    release.send(()).unwrap();
    let (status, body) = tokio::time::timeout(Duration::from_secs(5), transfer)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(ws.read_text("index.md").unwrap(), ORIGINAL);
    assert!(
        body["conflicts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| path == "index.md"),
        "{body}"
    );
    resume.send(()).unwrap();
    let (status, body) = foreign.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    check(
        &ws,
        &[BOTH[0], BOTH[1], ("other.md", Some(MoveLeg::Native))],
    );
}

#[tokio::test(start_paused = true)]
async fn expiry_in_a_suffix_replan_counts_the_retained_candidates_as_conflicts() {
    let (_cfg, _root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    plant(&ws);
    ws.write_text("other.md", "other\n").unwrap();
    let (at, release) = move_settle_hold::hold(ws.root(), "x.md");
    let (replanning, resume) = move_settle_hold::hold(ws.root(), "/replan");
    let mut transfer =
        tokio::spawn(async move { http(&state, "POST", "/api/fs/transfer", TRANSFER).await });
    at_move_seam("first settlement", "x.md", at, &mut transfer).await;
    rename(&ws, "other.md", "elsewhere.md");
    ws.reindex(None).unwrap();
    release.send(()).unwrap();
    at_move_seam("replan", "y.md", replanning, &mut transfer).await;
    tokio::time::advance(MOVE_CUTOFF + Duration::from_millis(1)).await;
    resume.send(()).unwrap();
    let (status, body) = transfer.await.unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["code"], "move_partial_busy");
    let witness = check(&ws, &BOTH[..1]);
    assert_eq!(witness.replans, [vec!["y.md"]]);
    assert!(
        witness.conflicts.iter().any(|path| path == "index.md"),
        "{witness:?}"
    );
    assert!(
        witness.conflicts.iter().any(|path| path == "shelf/x.md"),
        "{witness:?}"
    );
    assert_eq!(ws.read_text("index.md").unwrap(), ORIGINAL);
    assert_eq!(ws.read_text("shelf/x.md").unwrap(), "see [keep](keep.md)\n");
    assert_eq!(ws.read_text("y.md").unwrap(), "y\n");
}

#[cfg(any(windows, target_os = "macos"))]
#[tokio::test]
async fn case_folding_aliases_resolve_before_the_gate_and_preserve_the_requested_leaf() {
    let (_cfg, _root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    ws.create_dir("Notes").unwrap();
    ws.write_text("Notes/Draft.md", "draft\n").unwrap();
    if ws.read_text("notes/draft.md").is_err() {
        eprintln!("case-sensitive fixture, this check needs a folding directory");
        return;
    }
    for (uri, request) in [
        (
            "/api/move",
            r#"{"from":"notes/draft.md","to":"Notes/Draft.md"}"#,
        ),
        (
            "/api/fs/transfer",
            r#"{"op":"move","sources":["notes/draft.md"],"dest_dir":"NOTES"}"#,
        ),
    ] {
        let (status, body) = http(&state, "POST", uri, request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["items"], serde_json::json!([]));
    }
    OBSERVED
        .lock()
        .unwrap()
        .insert(ws.root().to_owned(), Witness::default());
    let (status, body) = http(
        &state,
        "POST",
        "/api/move",
        r#"{"from":"notes/draft.md","to":"NOTES/DRAFT.md"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    check(&ws, &[("Notes/Draft.md", Some(MoveLeg::CaseOnly))]);
    assert_eq!(body["items"][0]["from"]["path"], "Notes/Draft.md");
    assert_eq!(body["items"][0]["to"]["path"], "Notes/DRAFT.md");
}

#[tokio::test]
async fn a_live_link_to_an_uncertain_name_is_charged_without_a_graph_edge() {
    use super::super::text_safety_tests::{confirmed_unwritten_edit, push_at_end};
    let (_cfg, _root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    plant(&ws);
    let (page, _frames) = confirmed_unwritten_edit(&state, "live.md").await;
    let (other, _frames) = confirmed_unwritten_edit(&state, "other.md").await;
    let (wiki, _frames) = confirmed_unwritten_edit(&state, "nested/wiki.md").await;
    assert_eq!(push_at_end(&page, &ws, " [x](x.md#top)").await, "Ok(())");
    assert_eq!(push_at_end(&wiki, &ws, " [[x]]").await, "Ok(())");
    assert_eq!(push_at_end(&other, &ws, " `[x](x.md)`").await, "Ok(())");
    let (at, release) = move_settle_hold::hold(ws.root(), "");
    let transfer =
        tokio::spawn(async move { http(&state, "POST", "/api/fs/transfer", TRANSFER).await });
    tokio::time::timeout(Duration::from_secs(5), at)
        .await
        .unwrap()
        .unwrap();
    rename(&ws, "shelf/x.md", "elsewhere.md");
    ws.reindex(None).unwrap();
    release.send(()).unwrap();
    let (status, body) = transfer.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    check(&ws, BOTH);
    let conflicts = body["conflicts"].as_array().unwrap();
    assert!(conflicts.iter().any(|name| name == "live.md"), "{body}");
    assert!(
        conflicts.iter().any(|name| name == "nested/wiki.md"),
        "{body}"
    );
    assert!(!conflicts.iter().any(|name| name == "other.md"), "{body}");
    assert_eq!(
        page.session().http_read_view().content,
        "helloY [x](x.md#top)"
    );
}

#[tokio::test]
async fn a_record_outstanding_at_the_note_visit_blocks_the_rewrite() {
    let (_cfg, _root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    plant(&ws);
    ws.write_text("other.md", "other\n").unwrap();
    let (at, release) = move_rewrite_hold::hold(ws.root(), "index.md");
    let transfer =
        tokio::spawn(async move { http(&state, "POST", "/api/fs/transfer", TRANSFER).await });
    tokio::time::timeout(Duration::from_secs(5), at)
        .await
        .unwrap()
        .unwrap();
    let plan = ws
        .plan_rename("other.md", "new.md", None, &|| false)
        .unwrap();
    let preview = ws.preview_rewrite(&[plan], &|_| false, &|| false).unwrap();
    let held = preview.stands().unwrap();
    release.send(()).unwrap();
    let (status, body) = transfer.await.unwrap();
    assert!(held.finish().is_some());
    drop(preview);
    assert_eq!(status, StatusCode::OK, "{body}");
    check(&ws, BOTH);
    assert_eq!(ws.read_text("index.md").unwrap(), ORIGINAL);
    assert!(
        body["conflicts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "index.md"),
        "{body}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_case_move_cannot_downgrade_after_the_flush_decision() {
    use super::super::text_safety_tests::confirmed_unwritten_edit;
    use move_hooks::Point;
    let (_cfg, root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    let from = "outer/sub/note.md";
    let to = "outer/sub/NOTE.md";
    let (page, _frames) = confirmed_unwritten_edit(&state, from).await;
    if !ws.try_exists(to).unwrap() {
        std::fs::hard_link(root.path().join(from), root.path().join(to)).unwrap();
    }
    let _case = move_hooks::feed_case_only(ws.root(), from);
    let dir = ws.root().to_owned();
    let _change = move_hooks::observe(move |event| {
        if event.scope == dir && event.point == Point::ObserveList && event.item == "outer" {
            std::fs::rename(dir.join("outer"), dir.join("Outer"))?;
        }
        Ok(())
    });
    // A downgrade would reach the publication gap with unflushed text.
    let (mut gap, _release) = move_gap_hold::hold(ws.root(), from);
    let mut moving = tokio::spawn(async move {
        http(
            &state,
            "POST",
            "/api/move",
            r#"{"from":"outer/sub/note.md","to":"outer/sub/NOTE.md"}"#,
        )
        .await
    });
    let (status, body) = tokio::select! {
        answer = &mut moving => answer.unwrap(),
        Ok(()) = &mut gap => panic!("unflushed case change reached publication"),
    };
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "path_changed", "{body}");
    assert_eq!(page.session().http_read_view().content, "helloY");
}

//! Run both movement policies through the workspace router. A page's
//! proof is its accepted history, never just the bytes at the new name.

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use chan_workspace::move_hooks::{self, Point, Transition};
use chan_workspace::{Landed, MoveArm, Workspace};
use futures::StreamExt;
use serde_json::{json, Value};
use sha2::Digest;
use tokio_tungstenite::tungstenite::Message;

use super::doc_divert_tests::{answered, divert_app, entries_in, http, path_busy};
use super::text_safety_tests::{
    at_move_seam, confirmed_unwritten_edit, held_move_answered, push_at_end,
};
use crate::path_gate::doc_sessions::flush_session;
use crate::path_gate::session::doc::{
    test_wait_after_next_sync_attach,
    tests::{dial_query, next_frame, post_sync, send_text, serve},
};
use crate::state::AppState;

const MOVE: &str = r#"{"from":"a.md","to":"b.md"}"#;

fn settled(ws: &Workspace, count: usize) -> Vec<chan_workspace::DoneMapping> {
    let store = ws.move_store().unwrap();
    let open = store.open_intents().unwrap();
    assert!(
        open.intents.is_empty()
            && open.held.is_empty()
            && open.uncertain.is_empty()
            && open.unproved.is_empty(),
        "{open:?}"
    );
    let done = store.done_mappings().unwrap();
    assert_eq!(done.len(), count, "{done:?}");
    done
}

fn base(path: &str, epoch: &str) -> Value {
    json!({
        "path": path, "w": "subscriber", "client": "reader", "epoch": epoch,
        "version": 0, "base_sha256": format!("{:x}", sha2::Sha256::digest(b"hello")),
    })
}

async fn probe(state: &Arc<AppState>, path: &str, epoch: &str) -> Value {
    let (status, answer) = post_sync(state, base(path, epoch)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["frames"][0]["type"], "hello");
    answer["frames"][1].clone()
}

fn edit() -> Value {
    json!({"clientID": "author", "seq": 1, "changes": [5, [0, "Y"]]})
}

#[tokio::test]
async fn a_move_during_typing_lands_every_accepted_edit_once() {
    for (from, to, source, dest, route, body) in [
        ("a.md", "b.md", "a.md", "b.md", "/api/move", MOVE),
        (
            "d/sub/a.md",
            "shelf/d/sub/a.md",
            "d",
            "shelf/d",
            "/api/fs/transfer",
            r#"{"op":"move","sources":["d"],"dest_dir":"shelf"}"#,
        ),
    ] {
        let (_cfg, _root, state) = divert_app();
        let ws = state.workspace.test_workspace().unwrap();
        let _volume = move_hooks::volume(ws.root());
        ws.write_text(from, "hello").unwrap();
        let (address, server) = serve(state.clone()).await;
        let query = format!("path={from}&w=typing&client=author");
        let mut socket = dial_query(address, &query).await;
        assert_eq!(next_frame(&mut socket).await["type"], "hello");
        let snapshot = next_frame(&mut socket).await;
        assert_eq!(snapshot["doc"], "hello");
        let epoch = snapshot["epoch"].as_str().unwrap();
        let push = json!({"type":"push","epoch":epoch,"version":0,"updates":[edit()]});
        send_text(&mut socket, push.to_string()).await;
        assert_eq!(next_frame(&mut socket).await["updates"], json!([edit()]));
        assert_eq!(next_frame(&mut socket).await["type"], "push-ok");
        let docs = &state.workspace.docs;
        let legacy = docs
            .attach_wire(&ws, from, "old", None, None, None, false)
            .await
            .unwrap();
        let old = legacy.session().clone();
        let log = move_hooks::log(&[ws.root(), ws.editor_sessions().unwrap().root()]);
        let (at, release) = super::move_settle_hold::hold(ws.root(), source);
        let mut request = tokio::spawn({
            let state = state.clone();
            async move { http(&state, "POST", route, body).await }
        });
        at_move_seam("after publication", source, at, &mut request).await;
        let terminal = next_frame(&mut socket).await;
        let id = terminal["intent_id"].as_str().unwrap();
        assert_eq!(
            terminal,
            json!({
                "type":"moved","from":from,"to":to,"epoch":epoch,"intent_id":id,"done":false,
            })
        );
        let next = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .unwrap();
        let Some(Ok(Message::Close(Some(close)))) = next else {
            panic!("expected the close after moved, got {next:?}");
        };
        assert_eq!(u16::from(close.code), 1000);
        assert_eq!(close.reason.as_str(), "moved");
        assert!(legacy.terminated());
        assert_eq!(push_at_end(&legacy, &ws, "lost").await, "Err(Closed)");
        let ended = legacy.end();
        assert!(!ended.live);
        assert!(ended.items.iter().all(|item| matches!(item,
            crate::path_gate::doc_sessions::OutItem::Frame(s) if !s.contains("\"moved\""))));
        assert_eq!(old.attach_count(), 0);
        assert!(docs.get(from).is_none() && docs.get(to).is_none());
        assert_eq!(state.workspace.gate.moves.follow(from, epoch), Ok(None));
        assert_eq!(ws.read_text(to).unwrap(), "hello");
        assert_eq!(
            ws.move_store()
                .unwrap()
                .open_intents()
                .unwrap()
                .intents
                .len(),
            1
        );
        release.send(()).unwrap();
        let (status, response) = request.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{response}");
        let mut item = super::expected_move(source, dest);
        item["intent_id"] = id.into();
        assert_eq!(response["items"], json!([item]));
        let done = settled(&ws, 1);
        assert_eq!(done[0].intent_id(), id);
        let lineages: Vec<_> = done[0].lineages().map(|(a, b, l, _)| (a, b, l)).collect();
        assert_eq!(lineages, [(from, to, epoch)]);
        let decisions: Vec<_> = log
            .entries()
            .into_iter()
            .filter_map(|(point, _)| match point {
                Point::Durable(step) => Some(step),
                _ => None,
            })
            .collect();
        assert_eq!(decisions.first(), Some(&Transition::Sealed));
        assert!(
            decisions.ends_with(&[Transition::Installed, Transition::Completed]),
            "{decisions:?}"
        );
        let mut late = terminal.clone();
        late["done"] = true.into();
        assert_eq!(probe(&state, from, epoch).await, late);
        assert_eq!(
            probe(&state, to, epoch).await,
            json!({
                "type":"updates", "version":0, "epoch":epoch, "updates":[edit()],
            })
        );
        let session = docs.get(to).unwrap();
        assert!(!Arc::ptr_eq(&old, &session));
        assert_eq!(session.http_read_view().authority_version, 1);
        assert!(flush_session(&session, &ws, &state.self_writes).await);
        assert_eq!(ws.read_text(to).unwrap(), "helloY");
        assert!(!ws.try_exists(from).unwrap());
        server.abort();
    }
}

#[tokio::test]
async fn a_live_sync_exchange_caught_by_a_move_ends_at_moved() {
    for malformed in [false, true] {
        let (_cfg, _root, state) = divert_app();
        let ws = state.workspace.test_workspace().unwrap();
        let _volume = move_hooks::volume(ws.root());
        ws.write_text("a.md", "hello").unwrap();
        let old = state
            .workspace
            .docs
            .attach(&ws, "a.md", "first", None)
            .await
            .unwrap();
        let epoch = old.session().epoch();
        let mut sync = base("a.md", &epoch);
        let change = if malformed {
            json!(false)
        } else {
            json!({"clientID":"reader","seq":1,"changes":[5,[0,"X"]]})
        };
        sync["push"] = json!({"type":"push","epoch":epoch,"version":0,"updates":[change]});
        sync["flush"] = true.into();
        let (at, release) = test_wait_after_next_sync_attach(ws.root());
        let mut exchange = tokio::spawn({
            let state = state.clone();
            async move { post_sync(&state, sync).await }
        });
        at_move_seam("sync attach", "a.md", at, &mut exchange).await;
        assert_eq!(old.session().attach_count(), 2);
        let (status, response) = http(&state, "POST", "/api/move", MOVE).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let id = response["items"][0]["intent_id"].as_str().unwrap();
        release.send(()).unwrap();
        let (status, answer) = exchange.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{answer}");
        let frames = answer["frames"].as_array().unwrap();
        let types: Vec<_> = frames
            .iter()
            .map(|frame| frame["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            types,
            ["hello", "updates", "conflict", "flush", "moved"],
            "{answer}"
        );
        assert_eq!(
            frames.last().unwrap(),
            &json!({
                "type":"moved","from":"a.md","to":"b.md","epoch":epoch,"intent_id":id,"done":false,
            })
        );
        assert_eq!(old.session().attach_count(), 0);
        let session = state.workspace.docs.get("b.md").unwrap();
        assert_eq!(session.http_read_view().authority_version, 0);
        assert_eq!(session.attach_count(), 0);
        assert_eq!(ws.read_text("b.md").unwrap(), "hello");
    }
}

#[tokio::test]
async fn mixed_batches_dispatch_each_item_by_its_volume() {
    for fallback in [Some("a.md"), Some("b.md"), None] {
        let (_cfg, _root, state) = divert_app();
        let ws = state.workspace.test_workspace().unwrap();
        let _volume = move_hooks::volume(ws.root());
        let _forced = move_hooks::force_class(ws.root(), fallback, MoveArm::Fallback);
        let (a, _a_frames) = confirmed_unwritten_edit(&state, "a.md").await;
        let (b, _b_frames) = confirmed_unwritten_edit(&state, "b.md").await;
        let log = move_hooks::log(&[ws.root(), ws.editor_sessions().unwrap().root()]);
        let (at, release) = super::move_settle_hold::hold(ws.root(), "b.md");
        let mut moving = tokio::spawn({
            let state = state.clone();
            async move {
                http(
                    &state,
                    "POST",
                    "/api/fs/transfer",
                    r#"{"op":"move","sources":["a.md","b.md"],"dest_dir":"new/shelf"}"#,
                )
                .await
            }
        });
        at_move_seam("second settlement", "b.md", at, &mut moving).await;
        for key in ["a.md", "new/shelf/a.md", "b.md", "new/shelf/b.md"] {
            assert!(state.workspace.gate.fences().covers(key), "{key}");
        }
        let (status, response) = {
            release.send(()).unwrap();
            moving.await.unwrap()
        };
        assert_eq!(status, StatusCode::OK, "{response}");
        let done = settled(&ws, usize::from(fallback.is_some()));
        let entries = log.entries();
        let mut expected = Vec::new();
        for (from, to, page) in [
            ("a.md", "new/shelf/a.md", &a),
            ("b.md", "new/shelf/b.md", &b),
        ] {
            let arm = if fallback.is_none_or(|path| path == from) {
                MoveArm::Fallback
            } else {
                MoveArm::Stable
            };
            let mut item = super::expected_move(from, to);
            assert!(
                entries.contains(&(Point::Classified(arm), from.to_owned())),
                "{from} {entries:?}"
            );
            match arm {
                MoveArm::Stable => {
                    assert_eq!(done[0].src(), from);
                    assert_eq!(done[0].dst(), to);
                    item["intent_id"] = done[0].intent_id().into();
                    assert_eq!(
                        ws.read_text(to).unwrap(),
                        "hello",
                        "carrying must not flush"
                    );
                    let session = state.workspace.docs.get(to).unwrap();
                    assert_eq!(session.epoch(), page.session().epoch());
                    assert_eq!(session.http_read_view().content, "helloY");
                    assert!(session.test_flush_state().0);
                }
                MoveArm::Fallback => {
                    assert_eq!(ws.read_text(to).unwrap(), "helloY");
                    assert!(page.session().is_removed());
                }
            }
            expected.push(item);
        }
        assert_eq!(response["items"], json!(expected));
        assert!(state.workspace.gate.fences().is_empty());
    }
}

#[tokio::test]
async fn every_fallback_flush_precedes_even_the_first_stable_seal() {
    let (_cfg, _root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    let _forced = move_hooks::force_class(ws.root(), Some("b.md"), MoveArm::Fallback);
    let (a, _a_frames) = confirmed_unwritten_edit(&state, "a.md").await;
    let (b, _b_frames) = confirmed_unwritten_edit(&state, "b.md").await;
    b.session()
        .test_force_conflict("theirs".into(), &ws.stat("b.md").unwrap());
    let log = move_hooks::log(&[ws.root(), ws.editor_sessions().unwrap().root()]);
    let (status, response) = http(
        &state,
        "POST",
        "/api/fs/transfer",
        r#"{"op":"move","sources":["a.md","b.md"],"dest_dir":"new/shelf"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{response}");
    assert_eq!(response["code"], "unwritten_edits");
    assert_eq!(response["paths"], json!(["b.md"]));
    assert!(!log
        .entries()
        .iter()
        .any(|(point, _)| matches!(point, Point::Durable(_) | Point::NativeRename)));
    settled(&ws, 0);
    assert_eq!(entries_in(ws.root()).unwrap(), ["a.md", "b.md"]);
    assert_eq!(ws.read_text("a.md").unwrap(), "hello");
    assert_eq!(ws.read_text("b.md").unwrap(), "hello");
    assert!(state.workspace.gate.fences().is_empty());
    assert_eq!(push_at_end(&a, &ws, "Z").await, "Ok(())");
    assert_eq!(push_at_end(&b, &ws, "Z").await, "Ok(())");
}

#[tokio::test(start_paused = true)]
async fn an_exhausted_publication_admission_unwinds_to_the_source() {
    use crate::path_gate::{top_level, Op, ADMISSION_WAIT};
    let (_cfg, _root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    let (page, _frames) = confirmed_unwritten_edit(&state, "a.md").await;
    let epoch = page.session().epoch();
    let (moving, release) = held_move_answered(&state, "a.md", "b.md").await;
    let gate = &state.workspace.gate;
    let other = top_level(gate.admit(
        Op::Write,
        gate.test_generation(),
        vec!["other.md".into()],
        None,
    ))
    .await
    .unwrap();
    let start = tokio::time::Instant::now();
    release.send(()).unwrap();
    assert_eq!(moving.await.unwrap(), path_busy());
    assert_eq!(start.elapsed(), ADMISSION_WAIT * 3);
    drop(other);
    assert!(page.terminated());
    assert!(gate.fences().is_empty());
    settled(&ws, 0);
    assert_eq!(entries_in(ws.root()).unwrap(), ["a.md"]);
    assert_eq!(ws.read_text("a.md").unwrap(), "hello");
    assert_eq!(probe(&state, "a.md", &epoch).await["type"], "updates");
    let current = state.workspace.docs.get("a.md").unwrap();
    assert!(!Arc::ptr_eq(&current, page.session()));
    assert_eq!(current.epoch(), epoch);
    assert_eq!(current.http_read_view().content, "helloY");
}

#[tokio::test(start_paused = true)]
async fn a_busy_second_publication_keeps_the_settled_prefix() {
    for fallback in ["a.md", "b.md"] {
        let (_cfg, _root, state) = divert_app();
        let ws = state.workspace.test_workspace().unwrap();
        let _volume = move_hooks::volume(ws.root());
        let _forced = move_hooks::force_class(ws.root(), Some(fallback), MoveArm::Fallback);
        ws.write_text("a.md", "first").unwrap();
        ws.write_text("b.md", "second").unwrap();
        let (at, release) = super::move_settle_hold::hold(ws.root(), "a.md");
        let mut moving = tokio::spawn({
            let state = state.clone();
            async move {
                answered(
                    &state,
                    "POST",
                    "/api/fs/transfer",
                    r#"{"op":"move","sources":["a.md","b.md"],"dest_dir":"shelf"}"#,
                )
                .await
            }
        });
        at_move_seam("first settlement", "a.md", at, &mut moving).await;
        let gate = &state.workspace.gate;
        let other = crate::path_gate::top_level(gate.admit(
            crate::path_gate::Op::Write,
            gate.test_generation(),
            vec!["other.md".into()],
            None,
        ))
        .await
        .unwrap();
        release.send(()).unwrap();
        let (status, retry, answer) = moving.await.unwrap();
        drop(other);
        assert_eq!(
            (status, retry),
            (StatusCode::INTERNAL_SERVER_ERROR, None),
            "{answer}"
        );
        assert_eq!(answer["code"], "move_partial_busy");
        assert_eq!(answer["path"], "b.md");
        assert!(answer.get("items").is_none());
        settled(&ws, usize::from(fallback == "b.md"));
        assert_eq!(ws.read_text("shelf/a.md").unwrap(), "first");
        assert_eq!(ws.read_text("b.md").unwrap(), "second");
        assert!(!ws.try_exists("shelf/b.md").unwrap());
        assert!(!ws.try_exists("a.md").unwrap());
        assert!(gate.fences().is_empty());
    }
}

#[tokio::test]
async fn a_file_put_at_the_destination_before_publication_survives() {
    let (_cfg, _root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    let (page, _frames) = confirmed_unwritten_edit(&state, "a.md").await;
    let epoch = page.session().epoch();
    let (at, release) = super::move_exclusive_hold::hold(ws.root(), "a.md");
    let mut request = tokio::spawn({
        let state = state.clone();
        async move { http(&state, "POST", "/api/move", MOVE).await }
    });
    at_move_seam("exclusive", "a.md", at, &mut request).await;
    assert!(page.terminated());
    ws.write_text("b.md", "foreign").unwrap();
    let identity = Landed::observe(&ws, "b.md").evidence().unwrap();
    release.send(()).unwrap();
    let (status, response) = request.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{response}");
    assert_eq!(Landed::observe(&ws, "b.md").evidence().unwrap(), identity);
    assert_eq!(ws.read_text("b.md").unwrap(), "foreign");
    assert_eq!(ws.read_text("a.md").unwrap(), "hello");
    assert_eq!(probe(&state, "a.md", &epoch).await["type"], "updates");
    settled(&ws, 0);
}

async fn assert_unverified(state: &Arc<AppState>, path: &str, epoch: &str, replacement: &str) {
    let ws = state.workspace.test_workspace().unwrap();
    let docs = &state.workspace.docs;
    let session = docs.get(path).unwrap();
    assert_eq!(session.attach_count(), 0);
    assert_eq!(probe(state, path, epoch).await["reason"], "move-unverified");
    let (addr, server) = serve(state.clone()).await;
    let digest = format!("{:x}", sha2::Sha256::digest(b"hello"));
    let request =
        format!("path={path}&w=socket&client=reader&epoch={epoch}&version=0&base_sha256={digest}");
    let mut socket = dial_query(addr, &request).await;
    assert_eq!(next_frame(&mut socket).await["type"], "hello");
    assert_eq!(next_frame(&mut socket).await["reason"], "move-unverified");
    server.abort();
    assert_eq!(session.attach_count(), 0);
    assert_eq!(session.epoch(), epoch);
    assert_eq!(session.http_read_view().content, "helloY");
    session.test_backdate_dirty();
    docs.flush_pass(&ws, &state.self_writes).await;
    assert_eq!(ws.read_text(path).unwrap(), replacement);
    assert!(session.test_flush_state().0);
}

#[tokio::test]
async fn a_folder_move_keeps_the_proof_from_before_a_descendant_was_replaced() {
    for replacement in ["hello", "other"] {
        let (_cfg, _root, state) = divert_app();
        let ws = state.workspace.test_workspace().unwrap();
        let _volume = move_hooks::volume(ws.root());
        let (page, _frames) = confirmed_unwritten_edit(&state, "a/file.md").await;
        let epoch = page.session().epoch();
        let old = Landed::observe(&ws, "a/file.md").evidence().unwrap();
        let (at, release) = super::move_settle_hold::hold(ws.root(), "a");
        let mut moving = tokio::spawn({
            let state = state.clone();
            async move { http(&state, "POST", "/api/move", r#"{"from":"a","to":"b"}"#).await }
        });
        at_move_seam("before installation", "a", at, &mut moving).await;
        ws.write_text("b/file.md", replacement).unwrap();
        let new = Landed::observe(&ws, "b/file.md").evidence().unwrap();
        assert_ne!(old.stamp(), new.stamp());
        release.send(()).unwrap();
        let (status, response) = moving.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{response}");
        let done = settled(&ws, 1);
        let image = done[0].lineages().next().unwrap().3;
        assert_eq!(image.stamp(), old.stamp());
        assert_eq!(image.sha256(), old.sha256());
        assert_unverified(&state, "b/file.md", &epoch, replacement).await;
    }
}

#[tokio::test]
async fn a_second_move_keeps_an_unproved_targets_vouched_image() {
    for replacement in [None, Some("hello"), Some("other")] {
        let (_cfg, _root, state) = divert_app();
        let ws = state.workspace.test_workspace().unwrap();
        let _volume = move_hooks::volume(ws.root());
        let (page, _frames) = confirmed_unwritten_edit(&state, "a.md").await;
        let epoch = page.session().epoch();
        let (status, response) = http(&state, "POST", "/api/move", MOVE).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let first = settled(&ws, 1);
        let vouched = first[0].lineages().next().unwrap().3;
        if let Some(replacement) = replacement {
            ws.write_text("b.md", replacement).unwrap();
            let new = Landed::observe(&ws, "b.md").evidence().unwrap();
            assert_ne!(vouched.stamp(), new.stamp());
        }
        let (status, response) = http(
            &state,
            "POST",
            "/api/move",
            r#"{"from":"b.md","to":"c.md"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let done = settled(&ws, 2);
        let last = done.iter().find(|record| record.dst() == "c.md").unwrap();
        let image = last.lineages().next().unwrap().3;
        assert_eq!(image.stamp(), vouched.stamp());
        assert_eq!(image.sha256(), vouched.sha256());
        assert_eq!(image.size(), vouched.size());
        if let Some(replacement) = replacement {
            assert_unverified(&state, "c.md", &epoch, replacement).await;
        } else {
            assert_eq!(probe(&state, "c.md", &epoch).await["type"], "updates");
            for path in ["a.md", "b.md"] {
                let redirect = probe(&state, path, &epoch).await;
                assert_eq!(redirect["to"], "c.md");
                assert_eq!(redirect["intent_id"], last.intent_id());
            }
        }
    }
}

#[tokio::test]
async fn a_landed_move_whose_installation_fails_answers_recovery_pending() {
    use chan_workspace::sidecar_store::stages::Stage;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    // After the rename, interrupt I3, a checked source removal, and I4
    // independently. One failure succeeds on retry. Three transfer the
    // exact same cursor and both names to the recovery owner.
    let write = Point::Store(Stage::SwapTempSync);
    for (after_install, point, failures) in [
        (false, write, 1),
        (false, write, 3),
        (true, Point::PairRemove, 3),
        (true, write, 3),
    ] {
        let (_cfg, _root, state) = divert_app();
        let ws = state.workspace.test_workspace().unwrap();
        let _volume = move_hooks::volume(ws.root());
        let (page, _frames) = confirmed_unwritten_edit(&state, "a.md").await;
        let epoch = page.session().epoch();
        let attempts = Arc::new(AtomicUsize::new(0));
        let fault = move_hooks::observe({
            let attempts = Arc::clone(&attempts);
            let store = ws.editor_sessions().unwrap().root().to_path_buf();
            let root = ws.root().to_path_buf();
            let armed = AtomicBool::new(false);
            let key = std::sync::OnceLock::<String>::new();
            move |reached| {
                if reached.scope == root && reached.point == Point::RootInstalled {
                    armed.store(!after_install, Ordering::SeqCst);
                }
                if reached.scope != store {
                    return Ok(());
                }
                if reached.point == Point::Durable(Transition::Installed) {
                    armed.store(after_install, Ordering::SeqCst);
                }
                if armed.load(Ordering::SeqCst)
                    && reached.point == point
                    && (point == Point::PairRemove || reached.item.starts_with("moves/"))
                    && key.get_or_init(|| reached.item.to_owned()) == reached.item
                    && attempts.fetch_add(1, Ordering::SeqCst) < failures
                {
                    return Err(std::io::ErrorKind::StorageFull.into());
                }
                Ok(())
            }
        });
        let log = move_hooks::log(&[ws.root()]);
        let (status, retry, response) = answered(&state, "POST", "/api/move", MOVE).await;
        drop(fault);
        assert_eq!(retry, None, "{response}");
        assert!(page.terminated());
        assert_eq!(ws.read_text("b.md").unwrap(), "hello");
        assert!(!ws.try_exists("a.md").unwrap());
        let gate = &state.workspace.gate;
        let id = if failures == 1 {
            assert_eq!(attempts.load(Ordering::SeqCst), 2, "{response}");
            assert_eq!(status, StatusCode::OK, "{response}");
            response["items"][0]["intent_id"].as_str().unwrap()
        } else {
            assert_eq!(attempts.load(Ordering::SeqCst), 3, "{response}");
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{response}");
            assert_eq!(response["code"], "move_recovery_pending");
            assert_eq!(response["path"], "a.md");
            assert_eq!(response["destination"], "b.md");
            assert_eq!(gate.moves.follow("a.md", &epoch), Ok(None));
            assert!(state.workspace.docs.get("b.md").is_none());
            assert_eq!(
                ws.move_store()
                    .unwrap()
                    .open_intents()
                    .unwrap()
                    .intents
                    .len(),
                1
            );
            for path in ["a.md", "b.md"] {
                assert!(gate.fences().covers(path));
                assert_eq!(
                    answered(&state, "GET", &format!("/api/fs/{path}"), "").await,
                    path_busy()
                );
                let mut request = base(path, &epoch);
                request["push"] =
                    json!({"type":"push", "epoch":epoch, "version":0,"updates":[false]});
                assert_eq!(
                    answered(&state, "POST", "/api/doc/sync", &request.to_string()).await,
                    path_busy()
                );
            }
            crate::path_gate::entry(state.workspace.recovery.tick(&state.workspace)).await;
            response["intent_id"].as_str().unwrap()
        };
        assert!(gate.fences().is_empty());
        assert_eq!(settled(&ws, 1)[0].intent_id(), id);
        assert_eq!(
            gate.moves.follow("a.md", &epoch),
            Ok(Some(("b.md".into(), id.into())))
        );
        let session = state.workspace.docs.get("b.md").unwrap();
        assert_eq!(session.http_read_view().content, "helloY");
        assert_eq!(session.epoch(), epoch);
        assert_eq!(
            log.entries()
                .iter()
                .filter(|(point, _)| *point == Point::NativeRename)
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn dropping_the_request_on_either_side_of_the_first_rename_leaves_the_batch_owned() {
    for before in [true, false] {
        let (_cfg, _root, state) = divert_app();
        let ws = state.workspace.test_workspace().unwrap();
        let _volume = move_hooks::volume(ws.root());
        let (a, _a_frames) = confirmed_unwritten_edit(&state, "a.md").await;
        let (b, _b_frames) = confirmed_unwritten_edit(&state, "b.md").await;
        let (at, release) = if before {
            super::move_gap_hold::hold(ws.root(), "a.md")
        } else {
            super::move_settle_hold::hold(ws.root(), "a.md")
        };
        let mut moving = tokio::spawn({
            let state = state.clone();
            async move {
                http(
                    &state,
                    "POST",
                    "/api/fs/transfer",
                    r#"{"op":"move","sources":["a.md","b.md"],"dest_dir":"new"}"#,
                )
                .await
            }
        });
        at_move_seam("first item", "a.md", at, &mut moving).await;
        assert_eq!(ws.try_exists("a.md").unwrap(), before);
        assert_eq!(ws.try_exists("new/a.md").unwrap(), !before);
        moving.abort();
        assert!(moving.await.unwrap_err().is_cancelled());
        let gate = &state.workspace.gate;
        assert!(gate.fences().covers("b.md"));
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !gate.fences().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let done = settled(&ws, 2);
        assert_ne!(done[0].intent_id(), done[1].intent_id());
        for (src, dst, page) in [("a.md", "new/a.md", &a), ("b.md", "new/b.md", &b)] {
            assert!(page.terminated());
            assert!(!ws.try_exists(src).unwrap());
            assert_eq!(ws.read_text(dst).unwrap(), "hello");
            let session = state.workspace.docs.get(dst).unwrap();
            assert_eq!(session.epoch(), page.session().epoch());
            assert_eq!(session.http_read_view().content, "helloY");
            assert_eq!(session.http_read_view().authority_version, 1);
        }
    }
}

#[tokio::test]
async fn recovery_wakes_with_an_open_gate_and_a_readable_cell_after_refill() {
    use crate::path_gate::{moves::recovery, TenantWorkspace};
    use chan_workspace::sidecar_store::stages::Stage;
    use std::future::Future;
    use std::sync::Mutex;
    use std::task::{Context, Wake, Waker};

    // Observe readiness at notification, before the reset can run another
    // instruction. Polling recovery after the reset would hide a lost wake.
    struct Check {
        tenant: TenantWorkspace,
        ready: Mutex<Option<(bool, bool)>>,
    }
    impl Wake for Check {
        fn wake(self: Arc<Self>) {
            let open = self.tenant.gate.test_open();
            let readable = self.tenant.snapshot().is_ok();
            self.ready.lock().unwrap().get_or_insert((open, readable));
        }
    }

    let (_cfg, _root, state) = divert_app();
    let tenant = &state.workspace;
    let ws = tenant.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    let (_page, _frames) = confirmed_unwritten_edit(&state, "a.md").await;
    let (status, reply) = http(&state, "POST", "/api/move", MOVE).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let check = Arc::new(Check {
        tenant: tenant.clone(),
        ready: Mutex::new(None),
    });
    let waker = Waker::from(check.clone());
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    let mut worker = std::pin::pin!(recovery::run(tenant.clone(), stopped));
    assert!(worker
        .as_mut()
        .poll(&mut Context::from_waker(&waker))
        .is_pending());

    // Keep the workspace so reset must refill its cell. Replay cannot
    // prove this move yet, so the refill owes an immediate recovery pass.
    let store = ws.editor_sessions().unwrap().root();
    let _missed = move_hooks::fail_at(store, "moves", Point::Store(Stage::ProveDirSync), 1);
    let (status, reply) = http(
        &state,
        "POST",
        "/api/storage/reset",
        r#"{"mode":"workspace"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert!(tenant.gate.fences().covers("a.md"));
    assert_eq!(*check.ready.lock().unwrap(), Some((true, true)));
}

#[tokio::test]
async fn a_pending_redirect_chain_releases_only_its_reproved_prefixes() {
    use crate::path_gate::{session, top_level, Op};
    use chan_workspace::sidecar_store::stages::Stage;
    let (_cfg, _root, state) = divert_app();
    let tenant = &state.workspace;
    let ws = tenant.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    let (page, _frames) = confirmed_unwritten_edit(&state, "a.md").await;
    let epoch = page.session().epoch();
    for body in [MOVE, r#"{"from":"b.md","to":"c.md"}"#] {
        let (status, result) = http(&state, "POST", "/api/move", body).await;
        assert_eq!(status, StatusCode::OK, "{result}");
    }
    let _done = settled(&ws, 2);
    let gate = &tenant.gate;
    let store = ws.editor_sessions().unwrap().root();
    let barrier = |nth| move_hooks::fail_at(store, "moves", Point::Store(Stage::ProveDirSync), nth);
    {
        let _missed = barrier(1);
        top_level(session::load_recoveries(tenant, &ws)).await;
    }
    tenant.recovery.open(tenant);
    for path in ["a.md", "b.md", "c.md"] {
        assert!(gate.fences().covers(path), "{path}");
        assert!(gate.filter.coverage(path).is_none(), "{path}");
    }
    assert!(
        top_level(gate.admit(Op::Recover, gate.generation(), vec!["else.md".into()], None))
            .await
            .is_ok()
    );
    {
        let _second_missed = barrier(2);
        top_level(tenant.recovery.tick(tenant)).await;
    }
    assert!(!gate.fences().covers("a.md"));
    assert!(gate.fences().covers("b.md"));
    assert!(gate.fences().covers("c.md"));
    assert_eq!(
        post_sync(&state, base("a.md", &epoch)).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    top_level(tenant.recovery.tick(tenant)).await;
    assert!(gate.fences().is_empty());
    assert_eq!(probe(&state, "a.md", &epoch).await["to"], "c.md");
}

#[tokio::test]
async fn an_uncertain_publication_retries_its_proof_without_a_second_rename() {
    let (_cfg, _root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    let (page, _frames) = confirmed_unwritten_edit(&state, "a.md").await;
    let epoch = page.session().epoch();
    let log = move_hooks::log(&[ws.root()]);
    let _uncertain = move_hooks::fail_at(ws.root(), "a.md", Point::Published, 1);
    let _first = move_hooks::fail_at(ws.root(), "a.md", Point::ReplaySourceLook, 1);
    let (status, reply) = http(&state, "POST", "/api/move", MOVE).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let hits = |point| log.entries().iter().filter(|(p, _)| *p == point).count();
    assert_eq!(hits(Point::NativeRename), 1);
    assert_eq!(hits(Point::ReplaySourceLook), 2);
    assert_eq!(
        settled(&ws, 1)[0].intent_id(),
        reply["items"][0]["intent_id"].as_str().unwrap()
    );
    assert_eq!(probe(&state, "a.md", &epoch).await["to"], "b.md");
    assert_eq!(
        state
            .workspace
            .docs
            .get("b.md")
            .unwrap()
            .http_read_view()
            .content,
        "helloY"
    );
}

#[tokio::test]
async fn a_delayed_folder_proof_loads_the_drawing_and_both_reused_prefixes() {
    use super::scene_divert_tests::{elem, scene_body};
    use crate::path_gate::{session, top_level};
    use crate::state::test_support::workspace_app_state;
    use chan_workspace::sidecar_store::stages::Stage;

    let (cfg, root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    let original = "a/board.excalidraw";
    let moved = "b/board.excalidraw";
    ws.write_text(original, &scene_body(json!([]))).unwrap();
    let mut canvas = state
        .workspace
        .scenes
        .attach(&ws, original, "draw")
        .await
        .unwrap();
    let _frames = canvas.take_frames();
    canvas
        .push(vec![elem("mine", 1, 1, "a1")], None, None)
        .unwrap();
    let (status, reply) = http(&state, "POST", "/api/move", r#"{"from":"a","to":"b"}"#).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(!ws.read_text(moved).unwrap().contains("mine"));
    // Neither edit was present when the folder moved. Only a scan of
    // the skipped inventory can find them when the proof finally lands.
    let (first, _a) = confirmed_unwritten_edit(&state, "a/new.md").await;
    let (second, _b) = confirmed_unwritten_edit(&state, "b/new.md").await;
    let fresh = workspace_app_state(
        chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap(),
        root.path().to_owned(),
        ws.clone(),
    );
    let tenant = &fresh.workspace;
    {
        let store = ws.editor_sessions().unwrap().root();
        let _missed = move_hooks::fail_at(store, "moves", Point::Store(Stage::ProveDirSync), 1);
        top_level(session::load_recoveries(tenant, &ws)).await;
    }
    tenant.recovery.open(tenant);
    assert!(tenant.gate.fences().covers(moved));
    assert!(tenant.scenes.get(moved).is_none());
    for path in ["a/new.md", "b/new.md"] {
        assert!(tenant.gate.fences().covers(path));
        assert!(tenant.docs.get(path).is_none());
    }
    top_level(tenant.recovery.tick(tenant)).await;
    assert!(tenant.gate.fences().is_empty());
    assert!(tenant
        .scenes
        .get(moved)
        .unwrap()
        .authority_view()
        .0
        .contains("mine"));
    for (path, prior) in [("a/new.md", first), ("b/new.md", second)] {
        let loaded = tenant.docs.get(path).unwrap();
        assert_eq!(loaded.epoch(), prior.session().epoch());
        assert_eq!(loaded.http_read_view().content, "helloY");
    }
}

mod restart {
    use super::*;
    use crate::path_gate::doc_sessions::{changes::Effect, recovery};
    use crate::path_gate::{session, top_level};
    use crate::state::test_support::workspace_app_state;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    const CASE: &str = "CHAN_TEST_MOVE_SERVER_CASE";
    const CUT: i32 = 86;

    // The child exits inside the operation. No destructor, request drop
    // or flusher can complete a write on the way out. Both subsequent
    // opens use a fresh process, with no live move cursor or cached image.
    #[tokio::test]
    async fn an_interrupted_move_recovers_the_accepted_edit_on_two_cold_opens() {
        let cuts = [
            (Point::Planned, false),
            (Point::Durable(Transition::Sealed), false),
            (Point::NativeRename, false),
            (Point::Published, true),
            (Point::RootInstalled, true),
            (Point::PartInstalled, true),
            (Point::Durable(Transition::Installed), true),
            (Point::SourcesRemoved, true),
            (Point::Durable(Transition::Completed), true),
        ];
        let cases: Vec<_> = cuts
            .into_iter()
            .flat_map(|(point, landed)| [false, true].map(|folder| (point, landed, folder, None)))
            .chain([
                (Point::Published, true, true, Some("hello")),
                (Point::Published, true, true, Some("other")),
            ])
            .collect();
        if let Ok(case) = std::env::var(CASE) {
            let (point, landed, folder, replacement) = cases[case.parse::<usize>().unwrap()];
            let dir = std::env::var_os("CHAN_TEST_MOVE_SERVER_DIR").unwrap();
            let root = Path::new(&dir).join("notes");
            let lib =
                chan_workspace::Library::open_at(Path::new(&dir).join("config.toml")).unwrap();
            let ws = lib.open_workspace(&root).unwrap();
            let _volume = move_hooks::volume(ws.root());
            let state = Arc::new(workspace_app_state(lib, root, ws.clone()));
            let (from, to, body) = if folder {
                ("a/n.md", "b/n.md", r#"{"from":"a","to":"b"}"#)
            } else {
                ("a.md", "b.md", MOVE)
            };
            let Ok(epoch) = std::env::var("CHAN_TEST_MOVE_SERVER_EPOCH") else {
                let (page, _frames) = confirmed_unwritten_edit(&state, from).await;
                let epoch = page.session().epoch();
                let tree = ws.root().to_owned();
                let store = ws.editor_sessions().unwrap().root().to_owned();
                let stable = AtomicBool::new(false);
                let _cut = move_hooks::observe(move |at| {
                    if at.scope != tree && at.scope != store {
                        return Ok(());
                    }
                    if at.point == Point::Classified(MoveArm::Stable) {
                        stable.store(true, Ordering::SeqCst);
                    }
                    if at.point == point {
                        assert!(stable.load(Ordering::SeqCst));
                        println!("\nStable {epoch}");
                        std::process::exit(CUT);
                    }
                    Ok(())
                });
                let result = http(&state, "POST", "/api/move", body).await;
                panic!("{point:?} was not reached: {result:?}");
            };
            let tenant = &state.workspace;
            let gate = &tenant.gate;
            let path = if landed { to } else { from };
            assert_eq!(ws.try_exists(from).unwrap(), !landed);
            assert_eq!(ws.try_exists(to).unwrap(), landed);
            let original = Landed::observe(&ws, path).evidence().unwrap();
            top_level(session::load_recoveries(tenant, &ws)).await;
            tenant.recovery.open(tenant);
            let pending = landed
                && point != Point::Durable(Transition::Completed)
                && std::env::var("CHAN_TEST_MOVE_SERVER_PASS").unwrap() == "1";
            assert_eq!(gate.fences().covers(from), pending);
            assert_eq!(gate.fences().covers(to), pending);
            if pending {
                assert_eq!(gate.moves.follow(from, &epoch), Ok(None));
                assert_eq!(
                    answered(
                        &state,
                        "POST",
                        "/api/doc/sync",
                        &base(from, &epoch).to_string()
                    )
                    .await,
                    path_busy()
                );
            }
            top_level(tenant.recovery.tick(tenant)).await;
            assert!(gate.fences().is_empty());
            let done = settled(&ws, usize::from(landed));
            if let Some(bytes) = replacement {
                if let Some(doc) = tenant.docs.get(to) {
                    doc.test_backdate_dirty();
                }
                tenant.docs.flush_pass(&ws, &state.self_writes).await;
                assert_eq!(ws.read_text(to).unwrap(), bytes);
                assert_eq!(Landed::observe(&ws, to).evidence().unwrap(), original);
                assert_eq!(probe(&state, to, &epoch).await["reason"], "move-unverified");
            } else {
                assert_eq!(probe(&state, path, &epoch).await["type"], "updates");
                let doc = tenant.docs.get(path).unwrap();
                assert_eq!(doc.epoch(), epoch);
                assert_eq!(doc.http_read_view().authority_version, 1);
                assert_eq!(doc.http_read_view().content, "helloY");
            }
            if landed {
                let redirect = probe(&state, from, &epoch).await;
                assert_eq!(redirect["done"], true);
                assert_eq!(redirect["to"], to);
                assert_eq!(redirect["intent_id"], done[0].intent_id());
            }
            let pair = |key| recovery::load(&ws, recovery::RecoveryKind::Document, key).unwrap();
            assert!(pair(if landed { from } else { to }).record.is_none());
            let saved = pair(path);
            assert!(saved.aside.is_empty());
            let authority = saved.record.unwrap().authority;
            let latest = match saved.head {
                Some(head) => match head.text {
                    Effect::Changed(applied) => applied.text,
                    Effect::Unchanged => authority.content,
                },
                None => authority.content,
            };
            assert_eq!(latest, "helloY");
            return;
        }

        let (_, module) = module_path!().split_once("::").unwrap();
        let test =
            format!("{module}::an_interrupted_move_recovers_the_accepted_edit_on_two_cold_opens");
        for (case, (point, _, folder, replacement)) in cases.into_iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("notes");
            std::fs::create_dir(&root).unwrap();
            chan_workspace::Library::open_at(dir.path().join("config.toml"))
                .unwrap()
                .register_workspace(&root)
                .unwrap();
            let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", &test, "--nocapture", "--test-threads=1"])
                .env(CASE, case.to_string())
                .env("CHAN_TEST_MOVE_SERVER_DIR", dir.path())
                .env_remove("CHAN_TEST_MOVE_SERVER_EPOCH")
                .kill_on_drop(true);
            for pass in 0..=2 {
                command.env("CHAN_TEST_MOVE_SERVER_PASS", pass.to_string());
                let output = tokio::time::timeout(Duration::from_secs(60), command.output())
                    .await
                    .unwrap()
                    .unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(
                    output.status.code(),
                    Some(if pass == 0 { CUT } else { 0 }),
                    "{point:?} folder={folder} {replacement:?} pass {pass}: {stdout}\n{stderr}"
                );
                if pass == 0 {
                    let epoch = stdout
                        .lines()
                        .find_map(|s| s.strip_prefix("Stable "))
                        .unwrap();
                    command.env("CHAN_TEST_MOVE_SERVER_EPOCH", epoch);
                    if let Some(bytes) = replacement {
                        // Keep the old inode alive while substituting the
                        // descendant. Even an equal-byte copy is unrelated.
                        std::fs::rename(root.join("b/n.md"), dir.path().join("prior")).unwrap();
                        std::fs::write(root.join("b/n.md"), bytes).unwrap();
                    }
                } else {
                    assert!(stdout.contains("test result: ok. 1 passed;"), "{stdout}");
                }
            }
        }
    }
}

async fn delayed_record(disk: &str, expected: &str) {
    use crate::path_gate::{session, top_level};
    use crate::state::test_support::workspace_app_state;
    use chan_workspace::sidecar_store::stages::Stage;

    let (cfg, root, state) = divert_app();
    let ws = state.workspace.test_workspace().unwrap();
    let _volume = move_hooks::volume(ws.root());
    ws.write_text("a/old.md", "old").unwrap();
    let (status, reply) = http(&state, "POST", "/api/move", r#"{"from":"a","to":"b"}"#).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let path = "a/new.md";
    let (_page, _frames) = confirmed_unwritten_edit(&state, path).await;
    ws.write_text(path, disk).unwrap();
    let fresh = workspace_app_state(
        chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap(),
        root.path().to_owned(),
        ws.clone(),
    );
    let tenant = &fresh.workspace;
    {
        let store = ws.editor_sessions().unwrap().root();
        let _missed = move_hooks::fail_at(store, "moves", Point::Store(Stage::ProveDirSync), 1);
        top_level(session::load_recoveries(tenant, &ws)).await;
    }
    tenant.recovery.open(tenant);
    assert!(tenant.gate.fences().covers(path));
    top_level(tenant.recovery.tick(tenant)).await;
    assert!(tenant.gate.fences().is_empty());
    let page = tenant.docs.attach(&ws, path, "new", None).await.unwrap();
    assert_eq!(page.session().http_read_view().content, expected);
}

#[tokio::test]
async fn a_delayed_record_can_merge_into_its_claimed_history() {
    delayed_record("Xhello", "XhelloY").await;
}

#[tokio::test]
async fn a_delayed_record_can_settle_its_claimed_history_clean() {
    delayed_record("helloY", "helloY").await;
}

use super::*;
use crate::path_gate::doc_sessions::{HeldWrite, RecordGate};
use crate::path_gate::moves::filter::Coverage;
use chan_workspace::move_hooks::{self, Point};
use chan_workspace::{Landed, Proof, Relation, SourceState};

const A: &str = "a.excalidraw";
const B: &str = "b.excalidraw";
const C: &str = "c.excalidraw";

async fn dial(fx: &Fixture, path: &str, client: &str) -> Result<SceneAttachHandle, AttachError> {
    fx.registry
        .attach_in(
            &fx.workspace,
            path,
            "win",
            fx.registry.gate.test_generation(),
            Some(Board {
                client,
                resume: true,
            }),
        )
        .await
}

async fn redirects(fx: &Fixture, path: &str, to: &str, client: &str) {
    let Err(AttachError::Moved(frame)) = dial(fx, path, client).await else {
        panic!("expected redirect from {path} to {to}")
    };
    assert_eq!(
        serde_json::from_str::<Value>(&frame).unwrap(),
        json!({
            "type":"moved", "from":path, "to":to, "client":client, "intent_id":"intent", "done":true,
        })
    );
}

async fn unverified(fx: &Fixture, from: &str, to: &str) {
    for path in [from, to] {
        assert!(
            matches!(
                dial(fx, path, "board").await,
                Err(AttachError::MoveUnverified)
            ),
            "{path}"
        );
    }
}

async fn admit(fx: &Fixture, path: &str) -> Lease {
    let gate = &fx.registry.gate;
    path_gate::top_level(gate.admit(Op::Move, gate.test_generation(), vec![path.into()], None))
        .await
        .unwrap()
}

async fn end(fx: &Fixture, from: &str, to: &str) -> (SceneCarry, Landed) {
    let lease = admit(fx, from).await;
    let leaving = fx.registry.prepare_for_move(from, &lease).unwrap().unwrap();
    let session = &leaving.session;
    let dirty = session.holds_unwritten_text();
    assert!(fx
        .registry
        .checkpoint_move(&leaving, to, &fx.workspace, &fx.self_writes, &lease)
        .await
        .unwrap());
    let source = fx
        .registry
        .capture_move(&leaving, to, &lease)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source.path, from);
    assert_eq!(source.new_path, to);
    assert_eq!(dirty, source.state != SourceState::Clean);
    let image = source
        .vouched
        .unwrap_or_else(|| Landed::observe(&fx.workspace, from).evidence().unwrap());
    let carry = fx
        .registry
        .end_move(leaving, to, "intent", &lease)
        .await
        .unwrap();
    assert!(fx.registry.get(from).is_none());
    assert!(fx.registry.get(to).is_none());
    (carry, image)
}

fn publish(
    fx: &Fixture,
    carry: &SceneCarry,
    image: &Landed,
    relation: Relation,
) -> Arc<SceneSession> {
    std::fs::rename(
        fx.root.path().join(carry.path()),
        fx.root.path().join(carry.destination()),
    )
    .unwrap();
    let staged = carry.stage(image, relation);
    assert!(fx.registry.get(&staged.path).is_none());
    fx.registry
        .commit_scene(carry, Arc::clone(&staged))
        .unwrap();
    staged
}

async fn rename(fx: &Fixture, from: &str, to: &str) -> Arc<SceneSession> {
    let (carry, image) = end(fx, from, to).await;
    let session = publish(fx, &carry, &image, Relation::Same);
    fx.registry.release_boards("intent");
    session
}

fn draw(handle: &SceneAttachHandle) {
    handle
        .push(vec![elem("mine", 1, 10, "a1")], None, None)
        .unwrap();
}

fn overwrite_in_place(fx: &Fixture, path: &str, content: &str) {
    let name = fx.root.path().join(path);
    let stat = std::fs::metadata(&name).unwrap();
    assert_eq!(stat.len(), content.len() as u64);
    let before = Landed::observe(&fx.workspace, path);
    let number = before.number().unwrap();
    drop(before);
    std::fs::write(&name, content).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&name)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(stat.modified().unwrap()))
        .unwrap();
    let after = Landed::observe(&fx.workspace, path);
    assert_eq!(after.number(), Some(number));
    assert_eq!(
        std::fs::metadata(name).unwrap().modified().unwrap(),
        stat.modified().unwrap()
    );
}

#[tokio::test]
async fn a_board_binding_is_pinned_through_handoff_and_ordered_by_attachment() {
    let fx = fixture(&[(A, &body(json!([])))]);
    let _volume = move_hooks::volume(fx.workspace.root());
    let old = dial(&fx, A, "board").await.unwrap();
    drop(dial(&fx, A, "board").await.unwrap());
    // Last detach of the current attachment starts the original deadline.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(59)).await;
    let (carry, image) = end(&fx, A, B).await;
    tokio::time::advance(Duration::from_secs(5)).await;
    fx.registry.reap_pass();
    let session = publish(&fx, &carry, &image, Relation::Same);
    backdate_detach(&session);
    tokio::time::advance(Duration::from_secs(61)).await;
    fx.registry.reap_pass();
    assert!(fx.registry.lock_sessions().boards.pins(&session));
    assert!(matches!(
        dial(&fx, A, "board").await,
        Err(AttachError::Busy)
    ));
    fx.registry.release_boards("intent");
    tokio::time::advance(Duration::from_secs(59)).await;
    tokio::time::resume();
    redirects(&fx, A, B, "board").await;
    let successor = dial(&fx, B, "board").await.unwrap();
    drop(old);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    fx.registry.reap_pass();
    assert!(fx.registry.lock_sessions().boards.pins(successor.session()));
    tokio::time::resume();
    drop(successor);
    rename(&fx, B, C).await;
    redirects(&fx, A, C, "board").await;
    redirects(&fx, B, C, "board").await;
    rename(&fx, C, A).await;
    assert_eq!(dial(&fx, A, "board").await.unwrap().session().path, A);
    let mut from = A.to_owned();
    for index in 1..=9 {
        let path = format!("step-{index}.excalidraw");
        rename(&fx, &from, &path).await;
        from = path;
    }
    fx.workspace.write_text(A, &body(json!([]))).unwrap();
    assert!(matches!(
        dial(&fx, A, "board").await,
        Err(AttachError::MoveUnverified)
    ));
    assert!(fx.registry.get(A).is_none());
    redirects(&fx, "step-1.excalidraw", &from, "board").await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    fx.registry.reap_pass();
    tokio::time::resume();
    assert_eq!(dial(&fx, A, "board").await.unwrap().session().path, A);
}

#[tokio::test]
async fn an_aborted_board_move_restores_only_the_previous_relationship() {
    let fx = fixture(&[(A, &body(json!([])))]);
    let _volume = move_hooks::volume(fx.workspace.root());
    let first = dial(&fx, A, "board").await.unwrap();
    draw(&first);
    let (carry, _) = end(&fx, A, B).await;
    fx.registry.abort_scene(&carry).unwrap();
    assert!(matches!(
        dial(&fx, A, "board").await,
        Err(AttachError::Busy)
    ));
    fx.registry.release_boards("intent");
    let source = dial(&fx, A, "board").await.unwrap();
    assert!(matches!(
        first.push(vec![], None, None),
        Err(PushError::Closed)
    ));
    assert!(!Arc::ptr_eq(first.session(), source.session()));
    assert!(fx
        .registry
        .lock_sessions()
        .boards
        .witness(source.session())
        .is_none());
    fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
    assert!(fx.workspace.read_text(A).unwrap().contains("mine"));
    rename(&fx, A, B).await;
    let (carry, _) = end(&fx, B, C).await;
    fx.registry.abort_scene(&carry).unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    fx.registry.reap_pass();
    fx.registry.release_boards("intent");
    tokio::time::resume();
    redirects(&fx, A, B, "board").await;
    assert!(matches!(
        dial(&fx, C, "board").await,
        Err(AttachError::MoveUnverified)
    ));
    let text = fx.workspace.read_text(B).unwrap();
    fx.external_write_keeping_mtime(B, &text, fx.workspace.stat(B).unwrap().mtime_ns.unwrap());
    unverified(&fx, A, B).await;
}

#[tokio::test]
async fn a_cold_move_rebuilds_the_drawing_before_waking_its_flusher() {
    for replaced in [false, true] {
        let original = body(json!([]));
        let fx = fixture(&[(A, &original)]);
        let _volume = move_hooks::volume(fx.workspace.root());
        let first = dial(&fx, A, "board").await.unwrap();
        draw(&first);
        let (carry, image) = end(&fx, A, B).await;
        drop((carry, first));
        let recovery::Stored::Record(mut saved) =
            recovery::read(&fx.workspace, RecoveryKind::Scene, A).unwrap()
        else {
            panic!("the drawing must be checkpointed")
        };
        saved.path = B.into();
        recovery::store(&fx.workspace, &saved).unwrap();
        if replaced {
            fx.workspace.write_text(B, &original).unwrap();
        } else {
            std::fs::rename(fx.root.path().join(A), fx.root.path().join(B)).unwrap();
        }
        let staged = fx
            .registry
            .stage_cold_scene(&fx.workspace, B, &image, Relation::Same)
            .unwrap()
            .unwrap();
        assert!(fx.registry.get(B).is_none());
        assert!(staged.holds_unwritten_text());
        fx.registry
            .register_staged(std::slice::from_ref(&staged))
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let disk = fx.workspace.read_text(B).unwrap();
        if replaced {
            assert_eq!(disk, original);
            assert!(staged.holds_unwritten_text());
        } else {
            assert!(disk.contains("mine"));
            assert!(!staged.holds_unwritten_text());
        }
    }
}

#[tokio::test]
async fn a_carried_scene_renews_both_clients_and_proves_both_dial_legs() {
    let fx = fixture(&[(A, &body(json!([])))]);
    let _volume = move_hooks::volume(fx.workspace.root());
    let first = dial(&fx, A, "board").await.unwrap();
    let second = dial(&fx, A, "other").await.unwrap();
    draw(&first);
    let session = rename(&fx, A, B).await;
    drop((first, second));
    let before = Landed::observe(&fx.workspace, B).evidence().unwrap();
    fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
    assert!(!session.holds_unwritten_text());
    let written = fx.workspace.read_text(B).unwrap();
    assert!(written.contains("mine"));
    assert_ne!(
        Landed::observe(&fx.workspace, B).against(&before),
        Proof::Proved
    );
    for client in ["board", "other"] {
        redirects(&fx, A, B, client).await;
        let mut probe = dial(&fx, B, client).await.unwrap();
        assert_eq!(drain(&mut probe.take_frames())[0]["client"], client);
    }
    let gate = &fx.registry.gate;
    for covered in [
        Coverage::Held("hold".into()),
        Coverage::Pending("group".into()),
    ] {
        let held = matches!(covered, Coverage::Held(_));
        assert!(gate
            .filter
            .replace(gate.test_generation(), vec![(B.to_owned(), covered)], None));
        let answer = dial(&fx, A, "board").await;
        if held {
            assert!(matches!(answer, Err(AttachError::MoveUnverified)));
        } else {
            assert!(matches!(answer, Err(AttachError::Busy)));
        }
    }
    assert!(gate.filter.replace(gate.test_generation(), vec![], None));
    let time = fx.workspace.stat(B).unwrap().mtime_ns.unwrap();
    overwrite_in_place(&fx, B, &written.replace("mine", "else"));
    unverified(&fx, A, B).await;
    overwrite_in_place(&fx, B, &written);
    redirects(&fx, A, B, "board").await;
    fx.external_write_keeping_mtime(B, &written, time);
    unverified(&fx, A, B).await;
}

#[tokio::test]
async fn a_board_probe_observes_again_before_registration() {
    for replace in [false, true] {
        let content = body(json!([elem("mine", 1, 2, "a1")]));
        let fx = fixture(&[(A, &content)]);
        let _volume = move_hooks::volume(fx.workspace.root());
        let _board = dial(&fx, A, "board").await.unwrap();
        let session = rename(&fx, A, B).await;
        redirects(&fx, A, B, "board").await;
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (resume, release) = tokio::sync::oneshot::channel();
        fx.registry
            .test_hold_next_read(RecordGate { entered, release });
        let probe = dial(&fx, B, "board");
        tokio::pin!(probe);
        tokio::select! {
            _ = &mut probe => panic!("no final observation"),
            value = waiting => value.unwrap(),
        }
        if replace {
            let time = fx.workspace.stat(B).unwrap().mtime_ns.unwrap();
            fx.external_write_keeping_mtime(B, &content, time);
        } else {
            overwrite_in_place(&fx, B, &content.replace("mine", "else"));
        }
        resume.send(()).unwrap();
        assert!(matches!(probe.await, Err(AttachError::MoveUnverified)));
        assert_eq!(session.attach_count(), 0);
    }
}

#[tokio::test]
async fn a_failed_board_witness_does_not_publish_or_reseal_a_replacement() {
    for failure in ["replaced", "contradicted", "clean-replaced"] {
        let original = body(json!([]));
        let fx = fixture(&[(A, &original)]);
        let _volume = move_hooks::volume(fx.workspace.root());
        let handle = dial(&fx, A, "board").await.unwrap();
        if failure != "clean-replaced" {
            draw(&handle);
        }
        let (carry, image) = end(&fx, A, B).await;
        let relation = if failure == "contradicted" {
            Relation::Contradicted
        } else {
            Relation::Same
        };
        let session = publish(&fx, &carry, &image, relation);
        fx.registry.release_boards("intent");
        if failure != "contradicted" {
            fx.external_write_keeping_mtime(
                B,
                &original,
                fx.workspace.stat(B).unwrap().mtime_ns.unwrap(),
            );
            assert_ne!(
                Landed::observe(&fx.workspace, B).against(&image),
                Proof::Proved
            );
        }
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text(B).unwrap(), original);
        if failure != "clean-replaced" {
            assert!(session.holds_unwritten_text());
            assert!(session.lock_state().last_flush_error.is_some());
            let recovery::Stored::Record(saved) =
                recovery::read(&fx.workspace, RecoveryKind::Scene, B).unwrap()
            else {
                panic!("edits must remain in the moved drawing's record")
            };
            assert!(saved.authority.content.contains("mine"));
            assert_eq!(
                fx.registry.lock_sessions().boards.witness(&session),
                Some((image.clone(), false))
            );
        }
        unverified(&fx, A, B).await;
        let (second, sealed) = end(&fx, B, C).await;
        assert_eq!(sealed, image);
        let next = if failure == "contradicted" {
            Relation::Same
        } else {
            Relation::Contradicted
        };
        publish(&fx, &second, &sealed, next);
        fx.registry.release_boards("intent");
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text(C).unwrap(), original);
        unverified(&fx, A, C).await;
        unverified(&fx, B, C).await;
    }
}

#[tokio::test]
async fn a_carried_noncanonical_scene_still_requires_its_original_baseline() {
    for change in ["unchanged", "changed", "no-token"] {
        let original = body(json!([elem("base", 1, 1, "a0")]));
        let fx = fixture(&[(A, &original)]);
        let _volume = move_hooks::volume(fx.workspace.root());
        let handle = dial(&fx, A, "board").await.unwrap();
        draw(&handle);
        assert!(!handle.session().lock_state().baseline.verbatim);
        let disk = match change {
            "changed" => {
                let edited = original.replace("base", "them");
                overwrite_in_place(&fx, A, &edited);
                edited
            }
            "no-token" => {
                handle.session().lock_state().flushed_mtime_ns = None;
                original
            }
            _ => original,
        };
        let session = rename(&fx, A, B).await;
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let written = fx.workspace.read_text(B).unwrap();
        if change == "unchanged" {
            assert!(written.contains("mine"));
            assert!(!session.holds_unwritten_text());
        } else {
            assert_eq!(written, disk, "{change}");
            assert!(session.holds_unwritten_text());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_scene_flush_renews_only_after_publication() {
    let fx = fixture(&[(A, &body(json!([])))]);
    let _volume = move_hooks::volume(fx.workspace.root());
    let handle = dial(&fx, A, "board").await.unwrap();
    draw(&handle);
    let session = rename(&fx, A, B).await;
    let before = fx.workspace.read_text(B).unwrap();
    let flush = || {
        let (session, ws) = (session.clone(), fx.workspace.clone());
        tokio::spawn(async move { flush_session(&session, &ws, &SelfWrites::new()).await })
    };
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (_resume, release) = tokio::sync::oneshot::channel();
    session.test_hold_next_write(RecordGate { entered, release });
    let caller = flush();
    tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .unwrap()
        .unwrap();
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    assert_eq!(before, fx.workspace.read_text(B).unwrap());
    redirects(&fx, A, B, "board").await;
    let (held, gate) = HeldWrite::new();
    session.test_hold_in_next_write(gate);
    let caller = flush();
    assert!(held.entered());
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    assert!(held.release_and_end());
    assert!(crate::path_gate::doc_sessions::io_free(&session.io_lock).await);
    assert!(!session.holds_unwritten_text());
    assert!(fx.workspace.read_text(B).unwrap().contains("mine"));
    redirects(&fx, A, B, "board").await;
}

#[tokio::test]
async fn scene_checkpoint_overflow_at_either_spelling_takes_the_guarded_flush() {
    let long = format!("{}.excalidraw", "d".repeat(125));
    for overflow_source in [true, false] {
        let (from, dest) = if overflow_source {
            (long.as_str(), A)
        } else {
            (A, long.as_str())
        };
        for removed in [true, false] {
            // A large baseline and a tiny authority make the encoded pair
            // exceed the budget while the edit itself remains writable.
            let mut large = elem("large", 1, 2, "a1");
            large["text"] = json!("x".repeat(128 * 1024));
            let fx = fixture(&[(from, &body(json!([large])))]);
            let _volume = move_hooks::volume(fx.workspace.root());
            let handle = dial(&fx, from, "board").await.unwrap();
            let mut tombstone = elem("large", 2, 3, "a1");
            tombstone["isDeleted"] = json!(true);
            handle.push(vec![tombstone], None, None).unwrap();
            let session = handle.session();
            session.persist_record(&fx.workspace).await.unwrap();
            {
                // Choose a budget between the two spellings. Checking
                // just one name would accept exactly one of these moves.
                let mut st = session.lock_state();
                let mut record = session.record_for(&st).unwrap();
                record.path = A.to_owned();
                let size = serde_json::to_vec(&record).unwrap().len() as u64;
                st.write_budget = (size - recovery::record_budget(0) + 48) / 12;
                let mut record = session.record_for(&st).unwrap();
                assert!(record.authority.content.len() as u64 <= st.write_budget);
                assert_eq!(recovery::fits(&record), !overflow_source);
                record.path = dest.to_owned();
                assert_eq!(recovery::fits(&record), overflow_source);
            }
            if removed {
                std::fs::remove_file(fx.root.path().join(from)).unwrap();
            }
            let lease = admit(&fx, from).await;
            let leaving = fx.registry.prepare_for_move(from, &lease).unwrap().unwrap();
            let stored = fx
                .registry
                .checkpoint_move(&leaving, dest, &fx.workspace, &fx.self_writes, &lease)
                .await
                .unwrap();
            assert_eq!(stored, !removed);
            assert_eq!(session.holds_unwritten_text(), removed);
            assert_eq!(session.lock_state().recovery_pending, removed);
            let saved = recovery::read(&fx.workspace, RecoveryKind::Scene, from).unwrap();
            if removed {
                assert!(matches!(saved, recovery::Stored::Record(_)));
                assert!(!fx.workspace.try_exists(from).unwrap());
                assert!(fx
                    .registry
                    .capture_move(&leaving, dest, &lease)
                    .await
                    .is_err());
                drop(leaving);
                session.lock_state().write_budget = TEXT_WRITE_LIMIT;
                assert!(handle.push(vec![], None, None).is_ok());
            } else {
                assert!(matches!(saved, recovery::Stored::Missing));
                assert_eq!(
                    fx.workspace.read_text(from).unwrap(),
                    session.authority_view().0
                );
                let source = fx
                    .registry
                    .capture_move(&leaving, dest, &lease)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(source.state, SourceState::Clean);
            }
        }
    }
}

#[tokio::test]
async fn a_scene_repair_stages_privately_and_unwinds_by_pointer() {
    let fx = fixture(&[(A, &body(json!([]))), (B, &body(json!([])))]);
    let _volume = move_hooks::volume(fx.workspace.root());
    for path in [A, B] {
        let handle = dial(&fx, path, path).await.unwrap();
        draw(&handle);
        handle
            .session()
            .persist_record(&fx.workspace)
            .await
            .unwrap();
    }
    let registry = SceneRegistry::new();
    let gate = &registry.gate;
    let expected = gate.test_generation();
    assert!(gate
        .filter
        .replace(expected, vec![], Some("bad record".to_string())));
    let pass = gate
        .filter
        .begin_repair(
            expected,
            vec![(B.to_owned(), Coverage::Pending("pending".to_owned()))],
            [],
        )
        .unwrap();
    let staged = path_gate::top_level(registry.stage_recoveries(
        &fx.workspace,
        GoneFiles::Draft,
        expected,
        &pass,
    ))
    .await
    .unwrap();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].path, A);
    assert!(registry.sessions_snapshot().is_empty());
    registry.register_staged(&staged).unwrap();
    assert!(Arc::ptr_eq(&registry.get(A).unwrap(), &staged[0]));
    registry.unwind_staged(&staged);
    assert!(registry.get(A).is_none());
    let other = fx.registry.get(A).unwrap();
    registry
        .lock_sessions()
        .sessions
        .insert(A.to_owned(), other.clone());
    assert!(registry.register_staged(&staged).is_err());
    registry.unwind_staged(&staged);
    assert!(Arc::ptr_eq(&registry.get(A).unwrap(), &other));
}

#[tokio::test]
async fn a_missing_publication_number_never_becomes_board_authority() {
    let fx = fixture(&[(A, &body(json!([])))]);
    let _volume = move_hooks::volume(fx.workspace.root());
    let handle = dial(&fx, A, "board").await.unwrap();
    draw(&handle);
    let session = rename(&fx, A, B).await;
    let prior = Landed::observe(&fx.workspace, B).evidence().unwrap();
    let fault = move_hooks::fail_at(fx.workspace.root(), B, Point::NumberedCompare, 1);
    fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
    drop(fault);
    assert!(fx.workspace.read_text(B).unwrap().contains("mine"));
    assert_eq!(
        fx.registry.lock_sessions().boards.witness(&session),
        Some((prior.clone(), false))
    );
    unverified(&fx, A, B).await;
    let (carry, source) = end(&fx, B, C).await;
    assert_eq!(source, prior);
    fx.registry.abort_scene(&carry).unwrap();
    fx.registry.release_boards("intent");
    unverified(&fx, A, B).await;
}

#[tokio::test]
async fn an_aborted_folder_restores_every_drawing_in_one_map_change() {
    let fx = fixture(&[(A, &body(json!([]))), (B, &body(json!([])))]);
    let _volume = move_hooks::volume(fx.workspace.root());
    let _a = dial(&fx, A, "one").await.unwrap();
    let _b = dial(&fx, B, "two").await.unwrap();
    let (first, _) = end(&fx, A, C).await;
    let (second, _) = end(&fx, B, "d.excalidraw").await;
    let carries = [first, second];
    let other = fx.registry.attach(&fx.workspace, B, "other").await.unwrap();
    assert!(fx.registry.abort_scenes(&carries).is_err());
    assert!(fx.registry.get(A).is_none());
    assert!(Arc::ptr_eq(&fx.registry.get(B).unwrap(), other.session()));
    fx.registry.lock_sessions().sessions.remove(B);
    fx.registry.abort_scenes(&carries).unwrap();
    fx.registry.release_boards("intent");
    assert!(dial(&fx, A, "one").await.is_ok());
    assert!(dial(&fx, B, "two").await.is_ok());
}

async fn held_board_move(delayed: bool) {
    use crate::state::test_support::workspace_app_state;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let mut fx = fixture(&[(A, &body(json!([])))]);
    let _volume = move_hooks::volume(fx.workspace.root());
    let state = Arc::new(workspace_app_state(
        chan_workspace::Library::open_at(fx._cfg.path().join("config.toml")).unwrap(),
        fx.root.path().to_owned(),
        fx.workspace.clone(),
    ));
    let tenant = &state.workspace;
    fx.registry = tenant.scenes.clone();
    let first = dial(&fx, A, "board").await.unwrap();
    draw(&first);
    rename(&fx, A, B).await;
    redirects(&fx, A, B, "board").await;
    let (legacy, mut frames) = attach(&fx, B, "legacy").await;
    drain(&mut frames);

    // Lose the publication answer and its destination. A failed first
    // inspection leaves the same decision to the recovery owner.
    let root = fx.workspace.root().to_owned();
    let fault = move_hooks::observe(move |at| {
        if at.scope == root && at.item == B {
            match at.point {
                Point::Published => {
                    std::fs::rename(root.join(C), root.join("away.excalidraw"))?;
                    return Err(std::io::Error::other("lost publication"));
                }
                Point::ReplaySourceLook if delayed => return Err(std::io::Error::other("busy")),
                _ => {}
            }
        }
        Ok(())
    });
    let response = crate::router(state.clone())
        .oneshot(
            Request::post("/api/move")
                .header("content-type", "application/json")
                .body(Body::from(json!({"from":B, "to":C}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    drop(fault);
    assert_eq!(response.status(), 500);
    if delayed {
        assert!(matches!(
            legacy.push(vec![], None, None),
            Err(PushError::Moving)
        ));
        path_gate::top_level(tenant.recovery.tick(tenant)).await;
    }
    assert!(matches!(
        tenant.gate.filter.coverage(B),
        Some(Coverage::Held(_))
    ));
    let stopped = matches!(
        legacy.push(vec![elem("lost", 1, 11, "a2")], None, None),
        Err(PushError::Closed)
    );
    let refused = matches!(
        dial(&fx, A, "board").await,
        Err(AttachError::MoveUnverified)
    );
    assert!(
        stopped && refused,
        "closed: {stopped}, unverified: {refused}"
    );
    assert!(frames.is_closed());
    assert!(drain(&mut frames).is_empty());
    assert!(legacy.session().is_removed());

    path_gate::top_level(tenant.recovery.tick(tenant)).await;
    assert!(tenant.gate.filter.coverage(B).is_none());
    fx.workspace.write_text(A, &body(json!([]))).unwrap();
    fx.registry
        .attach_in(
            &fx.workspace,
            A,
            "fresh",
            tenant.gate.test_generation(),
            Some(Board {
                client: "board",
                resume: false,
            }),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn a_held_board_move_closes_legacy_and_stops_an_earlier_resume() {
    held_board_move(false).await;
}

#[tokio::test]
async fn a_held_board_move_in_recovery_also_closes_both_boards() {
    held_board_move(true).await;
}

#[tokio::test]
async fn a_board_resume_retries_an_unavailable_observation() {
    let fx = fixture(&[(A, &body(json!([])))]);
    let _volume = move_hooks::volume(fx.workspace.root());
    let _first = dial(&fx, A, "board").await.unwrap();
    let session = rename(&fx, A, B).await;
    for (path, nth) in [(A, 1), (B, 1), (B, 2)] {
        let _fault = move_hooks::fail_at(fx.workspace.root(), B, Point::ObserveRewalk, nth);
        assert!(matches!(
            dial(&fx, path, "board").await,
            Err(AttachError::Busy)
        ));
        assert_eq!(session.attach_count(), 0);
    }
    redirects(&fx, A, B, "board").await;
    assert!(dial(&fx, B, "board").await.is_ok());
}

#[tokio::test]
async fn a_cold_board_replaces_only_a_removed_session_and_forgets_its_binding() {
    let fx = fixture(&[(A, &body(json!([])))]);
    let old = dial(&fx, A, "board").await.unwrap();
    let fresh = Arc::new(SceneRegistry::new());
    let next = fresh.attach(&fx.workspace, A, "other").await.unwrap();
    let staged = std::slice::from_ref(next.session());
    assert!(fx.registry.register_staged(staged).is_err());
    assert!(fx.registry.lock_sessions().boards.pins(old.session()));
    old.session().mark_removed();
    fx.registry.register_staged(staged).unwrap();
    assert!(Arc::ptr_eq(&fx.registry.get(A).unwrap(), next.session()));
    assert!(!fx.registry.lock_sessions().boards.pins(old.session()));
}

#[tokio::test]
async fn a_board_resume_retries_a_change_inside_the_final_observation_once() {
    use std::sync::atomic::AtomicUsize;
    let content = body(json!([]));
    let fx = fixture(&[(A, &content), (C, &content)]);
    let _volume = move_hooks::volume(fx.workspace.root());
    let _first = dial(&fx, A, "board").await.unwrap();
    let session = rename(&fx, A, B).await;
    let root = fx.workspace.root().to_owned();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let _swapped = move_hooks::observe(move |at| {
        if at.scope == root
            && at.item == B
            && at.point == Point::ObserveRewalk
            && seen.fetch_add(1, Ordering::SeqCst) == 1
        {
            std::fs::rename(root.join(C), root.join(B))?;
        }
        Ok(())
    });
    assert!(matches!(
        dial(&fx, B, "board").await,
        Err(AttachError::MoveUnverified)
    ));
    assert_eq!(count.load(Ordering::SeqCst), 3);
    assert_eq!(session.attach_count(), 0);
}

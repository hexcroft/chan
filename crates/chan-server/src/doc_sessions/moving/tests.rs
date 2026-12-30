use super::super::tests::{fixture, Fixture};
use super::*;
use chan_workspace::{move_hooks, Landed, PartKind};
use serde_json::{json, Value};
use std::fs;
use tokio::time::Instant as Deadline;

const FROM: &str = "a.md";
const TO: &str = "b.md";

fn pair() -> [(String, String); 1] {
    [(FROM.to_owned(), TO.to_owned())]
}

async fn attached(fx: &Fixture, path: &str, client: Option<&str>) -> DocAttachHandle {
    fx.registry
        .attach_wire(&fx.workspace, path, "window", None, client, None, false)
        .await
        .unwrap()
}

async fn edit(fx: &Fixture, page: &DocAttachHandle, text: &str) {
    let image = page.session.lock_state().image.clone();
    let before = page.session.lock_state().text.clone();
    page.push_wire_at(
        Instant::now(),
        Ok(&fx.workspace),
        image.version,
        Some(&image.id),
        vec![WireUpdate {
            client_id: "reader".into(),
            seq: Some((image.version + 1).into()),
            changes: synthetic_changes(&before, text, "reader", DiffBudget::OffLock),
        }],
    )
    .await
    .unwrap();
}

async fn admit(fx: &Fixture) -> path_gate::Mutation<Claim> {
    let docs = &fx.registry;
    let prefixes = [FROM.to_owned(), TO.to_owned()];
    path_gate::top_level(docs.gate.admit_mutation(
        Op::Move,
        docs.gate.test_generation(),
        None,
        || docs.indexed_paths(&prefixes),
        |keys| docs.try_claim(&prefixes, keys),
    ))
    .await
    .unwrap()
}

async fn capture(fx: &Fixture, lease: &Lease) -> (Leaving, DocCarry) {
    let leaving = fx
        .registry
        .prepare_for_move(FROM, Deadline::now() + path_gate::ADMISSION_WAIT, lease)
        .await
        .unwrap()
        .unwrap();
    let carry = fx
        .registry
        .capture_move(&leaving, TO, &fx.workspace, &fx.self_writes, lease)
        .await
        .unwrap()
        .unwrap();
    (leaving, carry)
}

#[tokio::test]
async fn a_seal_preserves_the_journal_head_and_dirty_baseline_without_a_flush() {
    let fx = fixture(&[(FROM, "a\n")]);
    let _volume = move_hooks::volume(fx.workspace.root());
    fs::write(fx.root.path().join(FROM), "a\r\n").unwrap();
    let docs = &fx.registry;
    let named = attached(&fx, FROM, Some("reader")).await;
    let unnamed = attached(&fx, FROM, None).await;
    let epoch = named.session.epoch();
    edit(&fx, &named, "ab\n").await;
    edit(&fx, &named, "abc\n").await;
    let admitted = admit(&fx).await;
    let (leaving, carry) = capture(&fx, &admitted.lease).await;
    let manifest = docs
        .move_manifest(
            &fx.workspace,
            &pair(),
            std::slice::from_ref(&carry),
            vec![],
            false,
        )
        .unwrap();
    assert_eq!(manifest.lineages[0].epoch, epoch);
    assert_eq!(manifest.sources[0].state, SourceState::Dirty);
    assert!(manifest.files.iter().any(|p| p.part == PartKind::Journal));
    assert_eq!(
        manifest
            .files
            .iter()
            .find(|p| p.part == PartKind::Document)
            .unwrap()
            .old_token
            .as_deref(),
        Some("\"a.md\"")
    );
    let id = "f".repeat(32);
    docs.end_move(leaving, TO, &id, &admitted.lease)
        .await
        .unwrap();
    let named = named.end();
    let unnamed = unnamed.end();
    assert!(!named.live && !unnamed.live);
    assert!(named.session.closed.load(Ordering::SeqCst));
    assert!(docs.get(FROM).is_none());
    assert_eq!(docs.histories.pin_count(FROM), 0);
    let Some(OutItem::ErrorClose {
        frame,
        code: 1000,
        reason: "moved",
    }) = named.items.last()
    else {
        panic!("missing terminal move")
    };
    assert_eq!(
        serde_json::from_str::<Value>(frame).unwrap(),
        json!({
            "type": "moved", "from": FROM, "to": TO, "epoch": epoch, "intent_id": id, "done": false
        })
    );
    assert_eq!(
        named
            .items
            .iter()
            .filter(|item| matches!(item,
        OutItem::Frame(s) if s.contains("\"push-ok\"")))
            .count(),
        2
    );
    assert!(unnamed
        .items
        .iter()
        .all(|item| matches!(item, OutItem::Frame(s)
        if !s.contains("\"moved\"") && !s.contains("\"closed\""))));

    let staged = docs
        .stage_doc(&carry, Some(Relation::Contradicted), &admitted.claim)
        .unwrap();
    assert!(docs.get(TO).is_none());
    {
        let st = staged.lock_state();
        assert_eq!(st.image.id, epoch);
        assert_eq!(st.image.version, 2);
        assert_eq!(st.text, "abc\n");
        assert_eq!(st.baseline.content, "a\n");
        assert!(!st.baseline.verbatim);
        assert!(st.continuity_held && st.fold_owed && st.session_state.is_dirty());
    }
    docs.register_doc(&staged).unwrap();
    let successor = docs
        .stage_doc(&carry, Some(Relation::Same), &admitted.claim)
        .unwrap();
    assert!(docs.register_doc(&successor).is_err());
    docs.unwind_doc(&staged);
    docs.register_doc(&successor).unwrap();
    docs.unwind_doc(&staged);
    assert!(Arc::ptr_eq(&docs.get(TO).unwrap(), &successor));
    docs.unwind_doc(&successor);

    let cold = docs
        .stage_cold_doc(&fx.workspace, FROM, Relation::Same, &admitted.claim)
        .unwrap()
        .unwrap();
    assert_eq!(cold.epoch(), epoch);
    assert_eq!(cold.lock_state().image.version, 2);
    assert_eq!(cold.lock_state().text, "abc\n");
    let restored = docs.stage_doc(&carry, None, &admitted.claim).unwrap();
    docs.register_doc(&restored).unwrap();
    assert!(Arc::ptr_eq(&docs.get(FROM).unwrap(), &restored));
    assert_eq!(fs::read(fx.root.path().join(FROM)).unwrap(), b"a\r\n");
}

#[tokio::test]
async fn a_second_move_keeps_an_unproved_targets_vouched_image() {
    for replacement in ["one", "two"] {
        let fx = fixture(&[(FROM, "one")]);
        let _volume = move_hooks::volume(fx.workspace.root());
        let page = attached(&fx, FROM, Some("reader")).await;
        edit(&fx, &page, "dirty").await;
        let prior = path_gate::moves::Carried {
            epoch: page.session.epoch(),
            intent_id: "b".repeat(32),
            landed: Landed::observe(&fx.workspace, FROM).evidence().unwrap(),
        };
        fx.registry.gate.moves.seed("old.md", FROM, prior.clone());
        fx.workspace.write_text(FROM, replacement).unwrap();
        let now = Landed::observe(&fx.workspace, FROM).evidence().unwrap();
        assert_ne!(prior.landed, now);
        let admitted = admit(&fx).await;
        let (_leaving, carry) = capture(&fx, &admitted.lease).await;
        for live in [&[][..], std::slice::from_ref(&carry)] {
            let manifest = fx
                .registry
                .move_manifest(&fx.workspace, &pair(), live, vec![], false)
                .unwrap();
            assert_eq!(manifest.sources[0].vouched.as_ref(), Some(&prior.landed));
        }
    }
}

async fn reap(fx: &Fixture) -> String {
    let page = attached(fx, FROM, Some("reader")).await;
    let epoch = page.session.epoch();
    drop(page);
    fx.registry.test_reap_detached(FROM);
    assert_eq!(fx.registry.histories.pin_count(FROM), 0);
    epoch
}

async fn materialize(fx: &Fixture) {
    let fenced = admit(fx).await.into_fenced();
    let grant = fenced.grant(FROM, TO, &[]).unwrap();
    path_gate::top_level(fx.registry.materialize_reaped(
        &fx.workspace,
        &pair(),
        &fenced,
        &grant,
        Deadline::now() + Duration::from_secs(12),
    ))
    .await;
}

#[tokio::test]
async fn a_reaped_seed_requires_the_original_object_and_raw_bytes() {
    for change in ["none", "same-stat", "replaced"] {
        let fx = fixture(&[(FROM, "one")]);
        let _volume = move_hooks::volume(fx.workspace.root());
        let epoch = reap(&fx).await;
        let path = fx.root.path().join(FROM);
        let stamp = fs::metadata(&path).unwrap().modified().unwrap();
        match change {
            "same-stat" => fs::write(&path, "two").unwrap(),
            "replaced" => {
                fx.workspace.write_text(FROM, "one").unwrap();
            }
            _ => {}
        }
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(stamp))
            .unwrap();
        materialize(&fx).await;
        let selected = fx.registry.histories.selected_epoch(FROM).unwrap();
        assert_eq!(selected, (change == "none").then_some(epoch), "{change}");
        assert_eq!(fx.registry.histories.pin_count(FROM), 0);
    }
}

#[tokio::test]
async fn a_reaped_version_zero_cache_is_proved_within_two_seconds_or_dropped() {
    let fx = fixture(&[(FROM, "one"), ("peer.md", "other")]);
    let _volume = move_hooks::volume(fx.workspace.root());
    reap(&fx).await;
    let (entered, read) = tokio::sync::oneshot::channel();
    let (release, held) = std::sync::mpsc::channel();
    job_holds::REAPED.set(fx.workspace.root(), FROM, move || {
        let _ = entered.send(());
        let _ = held.recv_timeout(Duration::from_secs(8));
    });
    let task = async { tokio::time::timeout(Duration::from_secs(4), materialize(&fx)).await };
    let peer = async {
        tokio::time::timeout(Duration::from_secs(3), read)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fx.registry.histories.pin_count(FROM), 1);
        let peer = attached(&fx, "peer.md", Some("reader")).await;
        edit(&fx, &peer, "independent").await;
        assert_eq!(peer.session.lock_state().text, "independent");
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(2)).await;
    };
    let (finished, ()) = tokio::join!(task, peer);
    let count = fx.registry.histories.pin_count(FROM);
    let _ = release.send(());
    assert!(finished.is_ok());
    assert_eq!(count, 0);
    assert_eq!(fx.registry.histories.selected_epoch(FROM).unwrap(), None);
}

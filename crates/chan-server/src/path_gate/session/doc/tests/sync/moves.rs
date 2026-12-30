//! A named socket and the temporary attachment of a sync must agree
//! before either registers a page or decodes any edits.

use super::*;
use crate::path_gate::doc_sessions::{
    attach_probes::{At, Change},
    DocSession, RecordGate,
};
use crate::path_gate::moves::{
    filter::Coverage,
    presence_fault::{assert_consumed, inject, Fault},
    Carried,
};
use chan_workspace::{move_hooks, Landed};
use futures::StreamExt;
use std::fs;
use tokio_tungstenite::tungstenite::Message as Sent;
use tower::ServiceExt;

const NOTE: &str = "one note\n";
const MISSING: &str = "io error: not found: a.md";
const ID: &str = "aaaaaaaabbbbbbbbccccccccdddddddd";
const NEXT: &str = "aaaaaaaa111111112222222233333333";

#[derive(Clone, Copy, Debug)]
enum Wire {
    Socket,
    Sync,
}

const BOTH: [Wire; 2] = [Wire::Socket, Wire::Sync];

struct Tenant {
    state: Arc<AppState>,
    workspace: Arc<Workspace>,
    server: JoinHandle<()>,
    address: std::net::SocketAddr,
    root: TempDir,
    _cfg: TempDir,
}

impl Drop for Tenant {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Tenant {
    async fn serve_note() -> Self {
        let (cfg, root, state) = note_state();
        let workspace = state.workspace.test_workspace().unwrap();
        let (address, server) = serve(state.clone()).await;
        Self {
            state,
            workspace,
            server,
            address,
            root,
            _cfg: cfg,
        }
    }

    fn docs(&self) -> &Arc<DocRegistry> {
        &self.state.workspace.docs
    }

    fn note(&self) -> Arc<DocSession> {
        self.docs().get("a.md").unwrap()
    }

    async fn peer(&self) -> DocAttachHandle {
        self.docs()
            .attach(&self.workspace, "a.md", "peer", None)
            .await
            .unwrap()
    }

    async fn removed(&self) -> DocAttachHandle {
        let peer = self.peer().await;
        remove_the_note(&self.state, self.root.path()).await;
        let response = crate::router(self.state.clone())
            .oneshot(
                axum::http::Request::get("/api/fs/a.md")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(self.note().attach_count(), 1);
        peer
    }

    fn carried(&self, epoch: &str, id: &str) -> Carried {
        Carried {
            epoch: epoch.to_owned(),
            intent_id: id.to_owned(),
            landed: Landed::observe(&self.workspace, "a.md")
                .evidence()
                .expect("a stable file"),
        }
    }

    fn seed(&self, from: &str, to: &str, epoch: &str, id: &str) {
        self.docs()
            .gate()
            .moves
            .seed(from, to, self.carried(epoch, id));
    }

    fn cover(&self, path: &str, entry: Coverage) {
        let gate = self.docs().gate();
        assert!(gate
            .filter
            .replace(gate.generation(), vec![(path.to_owned(), entry)], None));
    }

    fn rotations(&self) -> usize {
        self.docs().attach_probe.rotations.load(Ordering::SeqCst)
    }

    async fn expect(&self, wire: Wire, body: Value, expected: &str) -> Value {
        let is_error = !matches!(expected, "moved" | "updates" | "snapshot");
        let frame = match wire {
            Wire::Socket => {
                let query = url::form_urlencoded::Serializer::new(String::new())
                    .extend_pairs(body.as_object().unwrap().iter().map(|(key, value)| {
                        (
                            key,
                            value
                                .as_str()
                                .map_or_else(|| value.to_string(), str::to_owned),
                        )
                    }))
                    .finish();
                let mut socket = dial_query(self.address, &query).await;
                assert_eq!(next_frame(&mut socket).await, hello());
                let frame = next_frame(&mut socket).await;
                if is_error {
                    assert_eq!(frame["reason"], expected, "{body} -> {frame}");
                    assert_policy_close(&mut socket, expected).await;
                } else if expected == "moved" {
                    let close = tokio::time::timeout(ATTACH_WINDOW, socket.next())
                        .await
                        .unwrap();
                    let Some(Ok(Sent::Close(Some(close)))) = close else {
                        panic!("expected a close after {frame}, got {close:?}");
                    };
                    assert_eq!(u16::from(close.code), 1000);
                    assert_eq!(close.reason.as_str(), "moved");
                }
                frame
            }
            Wire::Sync => {
                let response =
                    post_sync_response(&self.state, Some("application/json"), body.to_string())
                        .await;
                let status = response.status();
                let retry = response.headers().get(header::RETRY_AFTER).cloned();
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let answer: Value = serde_json::from_slice(&bytes).unwrap();
                if expected == "path-busy" {
                    assert_eq!(
                        status,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "{body} -> {answer}"
                    );
                    assert_eq!(retry.as_ref().unwrap(), "1");
                    assert_eq!(answer, json!({"error":"path busy","code":"path_busy"}));
                    return answer;
                }
                assert_eq!(status, StatusCode::OK, "{body} -> {answer}");
                let frames = frames(&answer);
                assert_eq!(frames[0], hello());
                if is_error || expected == "moved" {
                    assert_eq!(frames.len(), 2, "{body} -> {answer}");
                }
                frames[1].clone()
            }
        };
        if is_error {
            assert_eq!(frame["type"], "error", "{body} -> {frame}");
            assert_eq!(frame["reason"], expected, "{body} -> {frame}");
        } else {
            assert_eq!(frame["type"], expected, "{body} -> {frame}");
        }
        frame
    }

    async fn moved(&self, wire: Wire, from: &str, epoch: &str, id: &str) {
        let request = with(at(epoch, 0, NOTE), "path", json!(from));
        let moved = self.expect(wire, request, "moved").await;
        assert_eq!(
            moved,
            json!({
                "type":"moved", "from":from, "to":"a.md", "epoch":epoch, "intent_id":id, "done":true,
            })
        );
        assert!(self.docs().get(from).is_none());
    }
}

fn first() -> Value {
    json!({"path":"a.md","w":"win-1","client":"c1"})
}

#[tokio::test]
async fn a_named_attach_at_a_removed_session_with_no_file_is_refused_after_readiness() {
    let t = Tenant::serve_note().await;
    let _peer = t.removed().await;
    let session = t.note();
    for wire in BOTH {
        let error = t.expect(wire, first(), "attach-failed").await;
        assert_eq!(error["message"], MISSING);
        assert_eq!(session.attach_count(), 1);
    }
    let (mut unnamed, _) = attach_note(t.address).await;
    assert_eq!(next_frame(&mut unnamed).await, json!({"type":"removed"}));
    assert_eq!(session.attach_count(), 2);

    t.workspace.write_text("a.md", "back").unwrap();
    for wire in BOTH {
        let snapshot = t.expect(wire, first(), "snapshot").await;
        assert_eq!(snapshot["doc"], "back");
        assert_ne!(snapshot["epoch"], session.epoch());
    }
    assert!(!Arc::ptr_eq(&session, &t.note()));
}

#[tokio::test]
async fn a_named_attach_that_is_not_ready_answers_busy() {
    for wire in BOTH {
        for at in [At::First, At::Second] {
            for change in [Change::Freeze, Change::Mark, Change::Unsettle] {
                let t = Tenant::serve_note().await;
                let _peer = t.removed().await;
                let pending = &t.docs().attach_probe.change;
                *pending.lock().unwrap() = Some((at, change));
                t.expect(wire, first(), "path-busy").await;
                assert!(
                    pending.lock().unwrap().is_none(),
                    "{wire:?} {at:?} {change:?}"
                );
                assert_eq!(t.note().attach_count(), 1);
                assert!(t.note().is_removed());
            }
        }

        let t = Tenant::serve_note().await;
        let _peer = t.peer().await;
        let epoch = t.note().epoch();
        *t.docs().attach_probe.change.lock().unwrap() = Some((At::Rotate, Change::Unsettle));
        t.expect(wire, at(&epoch, 5, NOTE), "path-busy").await;
        assert_eq!(t.rotations(), 1);
        assert_eq!(t.note().epoch(), epoch);
        assert_eq!(t.note().attach_count(), 1);

        let t = Tenant::serve_note().await;
        let _peer = t.removed().await;
        let session = t.note();
        session.test_unsettle_lineage();
        t.workspace.write_text("a.md", "back").unwrap();
        t.expect(wire, first(), "path-busy").await;
        assert!(Arc::ptr_eq(&session, &t.note()));
        assert_eq!(session.attach_count(), 1);
        assert!(session.is_removed());
        t.expect(
            wire,
            with(first(), "client", json!("bad.client")),
            "attach-failed",
        )
        .await;
    }
}

#[tokio::test]
async fn a_classification_error_at_a_removed_document_answers_busy() {
    let t = Tenant::serve_note().await;
    let _peer = t.removed().await;
    let session = t.note();
    for fault in [
        Fault::Classify,
        Fault::Root,
        Fault::Recheck,
        Fault::Cancelled,
    ] {
        for wire in BOTH {
            inject(&t.workspace, "a.md", fault);
            t.expect(wire, first(), "path-busy").await;
            assert_consumed(&t.workspace, "a.md");
        }
        inject(&t.workspace, "a.md", fault);
        t.expect(Wire::Socket, json!({"path":"a.md","w":"old"}), "path-busy")
            .await;
        assert_consumed(&t.workspace, "a.md");
        assert!(session.is_removed());
        assert_eq!(session.attach_count(), 1);
    }
}

#[tokio::test]
async fn a_removed_document_distinguishes_an_unavailable_root_from_a_nonregular_file() {
    let t = Tenant::serve_note().await;
    let _peer = t.removed().await;
    let path = t.root.path().join("a.md");
    fs::create_dir(&path).unwrap();
    for wire in BOTH {
        assert_eq!(
            t.expect(wire, first(), "attach-failed").await["message"],
            MISSING
        );
    }
    #[cfg(unix)]
    {
        fs::remove_dir(&path).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success());
        for wire in BOTH {
            assert_eq!(
                t.expect(wire, first(), "attach-failed").await["message"],
                MISSING
            );
        }
    }
    // Windows keeps the open workspace directory from being renamed.
    #[cfg(not(windows))]
    {
        let parked = t._cfg.path().join("parked");
        fs::rename(t.root.path(), &parked).unwrap();
        for wire in BOTH {
            t.expect(wire, first(), "path-busy").await;
        }
        fs::create_dir(t.root.path()).unwrap();
        for wire in BOTH {
            t.expect(wire, first(), "path-busy").await;
        }
    }
    assert!(t.note().is_removed());
    assert_eq!(t.note().attach_count(), 1);
}

#[tokio::test]
async fn a_proved_removed_session_never_enters_rotation() {
    let t = Tenant::serve_note().await;
    let _peer = t.removed().await;
    let session = t.note();
    let epoch = session.epoch();
    for wire in BOTH {
        for request in [at(&epoch, 5, NOTE), at(&epoch, 0, "fork")] {
            let answer = t.expect(wire, request.clone(), "attach-failed").await;
            assert_eq!(answer["message"], MISSING);
            *t.docs().attach_probe.change.lock().unwrap() = Some((At::Second, Change::Freeze));
            t.expect(wire, request, "path-busy").await;
            assert_eq!(t.rotations(), 0);
            assert_eq!(session.epoch(), epoch);
            assert_eq!(session.attach_count(), 1);
        }
    }
}

fn edit(epoch: &str, version: u64, flush: bool) -> Value {
    let body = at(
        epoch,
        version,
        &format!("{NOTE}{}", "x".repeat(version as usize)),
    );
    let change = push(epoch, version, version + 1, json!([9 + version, [0, "x"]]));
    with(with(body, "push", change), "flush", json!(flush))
}

async fn advance(t: &Tenant, epoch: &str, version: u64, flush: bool) {
    let (status, answer) = post_sync(&t.state, edit(epoch, version, flush)).await;
    assert_eq!(status, StatusCode::OK);
    let heard = frames(&answer);
    assert!(
        heard.iter().any(|frame| frame["type"] == "push-ok"),
        "{answer}"
    );
    if flush {
        assert_eq!(heard.last().unwrap()["dirty"], false, "{answer}");
    }
}

const SELECTOR: &str = "lineage/f/a.md/record";

#[tokio::test]
async fn a_lost_probe_at_a_moved_target_rotates_nothing() {
    let t = Tenant::serve_note().await;
    let _volume = move_hooks::volume(t.workspace.root());
    let _peer = t.peer().await;
    let epoch = t.note().epoch();
    for version in 0..3 {
        advance(&t, &epoch, version, version == 2).await;
    }
    let file = t.workspace.editor_sessions().unwrap().root().join(SELECTOR);
    let bytes = fs::read(&file).unwrap();
    t.seed("old.md", "a.md", &epoch, ID);
    for wire in BOTH {
        for request in [at(&epoch, 5, NOTE), at(&epoch, 2, "fork")] {
            t.expect(wire, request, "move-unverified").await;
            assert_eq!(t.rotations(), 0);
            assert_eq!(t.note().epoch(), epoch);
            assert_eq!(t.note().http_read_view().authority_version, 3);
            assert_eq!(t.note().attach_count(), 1);
            assert_eq!(fs::read(&file).unwrap(), bytes);
        }
    }
}

#[tokio::test]
async fn a_lost_attach_at_a_path_no_move_reached_still_rotates() {
    let t = Tenant::serve_note().await;
    let _peer = t.peer().await;
    for wire in BOTH {
        let epoch = t.note().epoch();
        let snapshot = t.expect(wire, at(&epoch, 5, NOTE), "snapshot").await;
        assert_eq!(snapshot["reset"], "lost");
        assert_ne!(snapshot["epoch"], epoch);
    }
    assert_eq!(t.rotations(), 2);
}

#[tokio::test]
async fn a_carried_target_without_its_lineage_answers_move_unverified() {
    use chan_workspace::sidecar_store::stages::{self, Stage};
    let t = Tenant::serve_note().await;
    let _volume = move_hooks::volume(t.workspace.root());
    let (live, _) = opened(&t.state).await;
    t.seed("old.md", "a.md", ID, NEXT);
    for wire in BOTH {
        t.expect(wire, at(ID, 0, NOTE), "move-unverified").await;
        assert_eq!(t.note().epoch(), live);
        assert_eq!(t.note().attach_count(), 0);
    }
    t.docs().test_reap_detached("a.md");
    let store = t.workspace.editor_sessions().unwrap().root().to_path_buf();
    let selector = store.join(SELECTOR);
    assert!(!selector.exists());
    for wire in BOTH {
        t.expect(wire, at(ID, 0, NOTE), "move-unverified").await;
        assert!(!selector.exists());
        assert!(t.docs().get("a.md").is_none());
    }
    fs::create_dir_all(selector.parent().unwrap()).unwrap();
    fs::write(&selector, b"broken").unwrap();
    for wire in BOTH {
        t.expect(wire, at(ID, 0, NOTE), "move-unverified").await;
        let root = store.clone();
        let _error = stages::observe(move |at, key, stage| {
            if at == root && key == SELECTOR && stage == Stage::ReadOpen {
                return Err(std::io::Error::other("selector unavailable"));
            }
            Ok(())
        });
        t.expect(wire, at(ID, 0, NOTE), "path-busy").await;
        assert_eq!(fs::read(&selector).unwrap(), b"broken");
        assert_eq!(fs::read_dir(selector.parent().unwrap()).unwrap().count(), 1);
        assert!(t.docs().get("a.md").is_none());
    }
}

#[tokio::test]
async fn a_carried_target_replaced_after_lookup_answers_move_unverified() {
    let t = Tenant::serve_note().await;
    let _volume = move_hooks::volume(t.workspace.root());
    let _peer = t.peer().await;
    let epoch = t.note().epoch();
    advance(&t, &epoch, 0, false).await;
    t.seed("old.md", "a.md", &epoch, ID);
    for wire in BOTH {
        t.moved(wire, "old.md", &epoch, ID).await;
    }
    let file = t.root.path().join("a.md");
    let when = fs::metadata(&file).unwrap().modified().unwrap();
    fs::rename(&file, t.root.path().join("unlinked.md")).unwrap();
    fs::write(&file, NOTE).unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(when)
        .unwrap();
    assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), when);
    for wire in BOTH {
        t.expect(wire, at(&epoch, 0, NOTE), "move-unverified").await;
        assert_eq!(t.note().epoch(), epoch);
        assert_eq!(t.note().attach_count(), 1);
        assert_eq!(t.note().http_read_view().content, format!("{NOTE}x"));
        assert_eq!(t.rotations(), 0);
    }
}

const EXPIRED: Duration = Duration::from_secs(7 * 24 * 3600 + 1);

#[tokio::test]
async fn a_named_attach_at_a_vacated_path_follows_done_to_its_end() {
    let t = Tenant::serve_note().await;
    let _volume = move_hooks::volume(t.workspace.root());
    let (epoch, _) = opened(&t.state).await;
    advance(&t, &epoch, 0, true).await;
    t.seed("old.md", "mid.md", &epoch, ID);
    t.seed("mid.md", "a.md", &epoch, NEXT);
    for wire in BOTH {
        t.moved(wire, "old.md", &epoch, NEXT).await;
        assert_eq!(t.note().attach_count(), 0);
    }
    t.docs().test_reap_detached("a.md");
    for wire in BOTH {
        t.moved(wire, "old.md", &epoch, NEXT).await;
        assert!(
            t.docs().get("a.md").is_none(),
            "redirect must leave the target cold"
        );
    }
    let gate = t.docs().gate();
    gate.moves
        .seed_aged("expired.md", "a.md", t.carried(&epoch, NEXT), EXPIRED);
    t.seed("bad.md", "mid.md", &epoch, ID);
    t.seed("mid.md", "a.md", &epoch, ID);
    t.seed("vacated.md", "gone.md", &epoch, NEXT);
    for wire in BOTH {
        for (from, expected) in [
            ("expired.md", "attach-failed"),
            ("bad.md", "move-unverified"),
            ("vacated.md", "move-unverified"),
        ] {
            t.expect(
                wire,
                with(at(&epoch, 0, NOTE), "path", json!(from)),
                expected,
            )
            .await;
            assert!(t.docs().get(from).is_none());
        }
    }
}

#[tokio::test]
async fn a_redirect_retries_from_the_first_hop_when_the_table_changes() {
    for wire in BOTH {
        let t = Tenant::serve_note().await;
        let _volume = move_hooks::volume(t.workspace.root());
        let (epoch, _) = opened(&t.state).await;
        t.seed("old.md", "mid.md", &epoch, ID);
        let moves = t.docs().gate().moves.clone();
        let mut publish = Some(t.carried(&epoch, NEXT));
        let hook = &t.docs().attach_probe.after_hop;
        *hook.lock().unwrap() = Some(Box::new(move || {
            if let Some(next) = publish.take() {
                moves.seed("mid.md", "a.md", next);
            }
        }));
        t.moved(wire, "old.md", &epoch, NEXT).await;
        let moves = t.docs().gate().moves.clone();
        let other = t.carried(&epoch, ID);
        *hook.lock().unwrap() = Some(Box::new(move || {
            moves.seed("other.md", "last.md", other.clone());
        }));
        t.expect(
            wire,
            with(at(&epoch, 0, NOTE), "path", json!("old.md")),
            "path-busy",
        )
        .await;
        assert!(t.docs().get("old.md").is_none());
        assert_eq!(t.note().attach_count(), 0);
    }
}

#[tokio::test]
async fn a_carried_stop_covers_only_named_same_epoch_requests_while_done_lives() {
    for wire in BOTH {
        let t = Tenant::serve_note().await;
        let _volume = move_hooks::volume(t.workspace.root());
        let peer = t.peer().await;
        let epoch = t.note().epoch();
        t.seed("a.md", "mid.md", &epoch, ID);
        t.seed("mid.md", "a.md", &epoch, NEXT);
        t.moved(wire, "mid.md", &epoch, NEXT).await;
        t.expect(wire, at(&epoch, 5, NOTE), "move-unverified").await;
        let fresh = t.expect(wire, first(), "snapshot").await;
        assert_eq!(fresh["epoch"], epoch);
        assert_eq!(t.rotations(), 0);

        // The version was past the head at the first check. The peer's
        // edit reaches the store before settlement retakes the slot.
        let (entered, ready) = tokio::sync::oneshot::channel();
        let (release, go) = tokio::sync::oneshot::channel();
        *t.docs().attach_probe.before_settle.lock().unwrap() = Some(RecordGate {
            entered,
            release: go,
        });
        let request = at(&epoch, 1, &format!("{NOTE}x"));
        let push_during_settlement = async {
            tokio::time::timeout(ATTACH_WINDOW, ready)
                .await
                .unwrap()
                .unwrap();
            let update =
                serde_json::from_value(json!({"clientID":"peer","changes":[9,[0,"x"]]})).unwrap();
            peer.push(Ok(&t.workspace), 0, Some(&epoch), vec![update])
                .await
                .unwrap();
            release.send(()).unwrap();
        };
        tokio::join!(
            t.expect(wire, request.clone(), "updates"),
            push_during_settlement
        );
        t.expect(wire, request, "updates").await;
        assert_eq!(t.rotations(), 0);
        assert_eq!(t.note().epoch(), epoch);

        t.docs()
            .gate()
            .moves
            .seed_aged("mid.md", "a.md", t.carried(&epoch, NEXT), EXPIRED);
        let expired = t.expect(wire, at(&epoch, 5, NOTE), "snapshot").await;
        assert_eq!(expired["reset"], "lost");
        let replacement = t.note().epoch();
        assert_ne!(replacement, epoch);
        t.seed("mid.md", "a.md", &epoch, NEXT);
        let other = t.expect(wire, at(&replacement, 5, NOTE), "snapshot").await;
        assert_eq!(other["reset"], "lost");
        assert_ne!(t.note().epoch(), replacement);
        assert_eq!(t.rotations(), 2);
    }

    let t = Tenant::serve_note().await;
    let _volume = move_hooks::volume(t.workspace.root());
    let (epoch, _) = opened(&t.state).await;
    t.seed("old.md", "a.md", &epoch, ID);
    let body = json!({"path":"a.md","w":"old","version":5,"epoch":epoch});
    let snapshot = t.expect(Wire::Socket, body, "snapshot").await;
    assert_ne!(snapshot["epoch"], epoch);
    assert_eq!(t.rotations(), 1);
}

#[tokio::test]
async fn move_table_answers_decode_no_push() {
    let t = Tenant::serve_note().await;
    let _volume = move_hooks::volume(t.workspace.root());
    let (epoch, _) = opened(&t.state).await;
    t.seed("old.md", "a.md", &epoch, ID);
    let gate = t.docs().gate();
    let decodes = &t.docs().attach_probe.decodes;
    let malformed = json!({"type":"push", "epoch": epoch, "version":0, "updates":[false]});
    let body = with(at(&epoch, 0, NOTE), "push", malformed);
    for (path, coverage, expected) in [
        ("old.md", None, "moved"),
        (
            "held.md",
            Some(Coverage::Held(ID.to_owned())),
            "move-unverified",
        ),
        (
            "pending.md",
            Some(Coverage::Pending(ID.to_owned())),
            "path-busy",
        ),
    ] {
        if let Some(coverage) = coverage {
            t.cover(path, coverage);
        }
        let request = with(body.clone(), "path", json!(path));
        let mut bad_header = request.clone();
        bad_header["push"]["version"] = json!(1);
        let before = gate.test_attempts();
        let (status, answer) = post_sync(&t.state, bad_header).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
        assert_eq!(gate.test_attempts(), before);
        t.expect(Wire::Sync, request, expected).await;
        t.expect(
            Wire::Socket,
            with(at(&epoch, 0, NOTE), "path", json!(path)),
            expected,
        )
        .await;
        let legacy = if path == "pending.md" {
            "path-busy"
        } else {
            "attach-failed"
        };
        t.expect(
            Wire::Socket,
            json!({"path":path, "w":"old","epoch":epoch,"version":0}),
            legacy,
        )
        .await;
        assert_eq!(decodes.load(Ordering::SeqCst), 0);
        assert!(t.docs().get(path).is_none());
    }
    let (status, answer) = post_sync(&t.state, body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(frames(&answer).last().unwrap()["reason"], "malformed-frame");
    assert_eq!(decodes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_open_whose_source_cannot_be_observed_holds_both_names_at_startup() {
    let t = Tenant::serve_note().await;
    let ws = &t.workspace;
    let _volume = move_hooks::volume(ws.root());
    let (src, dst) = ("pending.md", "new.md");
    ws.write_text(src, "kept").unwrap();
    let class = chan_workspace::MoveClass::classify(ws, src, dst).unwrap();
    let rename = ws.plan_rename(src, dst, None, &|| false).unwrap();
    let plan = ws.plan_move(&class, &rename).unwrap();
    let sources = plan.read_sources(ws, Default::default()).unwrap();
    let sealed = plan.seal(ws, sources);
    assert!(sealed.is_ok());
    drop(sealed);
    let _fault = move_hooks::fail_at(ws.root(), src, move_hooks::Point::ReplaySourceLook, 1);
    let gate = t.docs().gate();
    assert!(
        crate::path_gate::top_level(crate::path_gate::moves::load(
            &t.state.workspace,
            ws,
            gate.test_generation()
        ))
        .await
    );
    t.docs().ensure_inventory(ws).await;
    t.state.workspace.recovery.open(&t.state.workspace);
    for path in [src, dst] {
        assert!(gate.filter.coverage(path).is_none());
        assert!(gate.fences().covers(path));
        for wire in [Wire::Socket, Wire::Sync] {
            t.expect(wire, with(first(), "path", json!(path)), "path-busy")
                .await;
        }
        assert!(t.docs().get(path).is_none());
    }
    assert_eq!(fs::read(ws.root().join(src)).unwrap(), b"kept");
    assert!(!ws.try_exists(dst).unwrap());
    let tenant = &t.state.workspace;
    for attempt in 1..=3 {
        let _again = move_hooks::fail_at(ws.root(), src, move_hooks::Point::ReplaySourceLook, 1);
        crate::path_gate::top_level(tenant.recovery.tick(tenant)).await;
        assert_eq!(tenant.recovery.notices().len(), usize::from(attempt == 3));
        assert!(gate.fences().covers(src) && gate.fences().covers(dst));
    }
    let owner = tenant.recovery.clone();
    let root = ws.root().to_owned();
    let observed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = observed.clone();
    let _during = move_hooks::observe(move |at| {
        if at.scope == root && at.point == move_hooks::Point::ReplaySourceLook {
            assert_eq!(owner.notices().len(), 1, "retry has not succeeded yet");
            seen.store(true, Ordering::SeqCst);
        }
        Ok(())
    });
    crate::path_gate::top_level(tenant.recovery.tick(tenant)).await;
    assert!(observed.load(Ordering::SeqCst));
    assert!(!gate.fences().covers(src) && !gate.fences().covers(dst));
    assert!(tenant.recovery.notices().is_empty());
    assert_eq!(fs::read(ws.root().join(src)).unwrap(), b"kept");
}

#[tokio::test]
async fn an_unreadable_move_store_stays_busy_until_a_complete_repair() {
    let t = Tenant::serve_note().await;
    let tenant = &t.state.workspace;
    let ws = &t.workspace;
    let _volume = move_hooks::volume(ws.root());
    let store = ws.editor_sessions().unwrap().root().join("moves");
    fs::create_dir_all(&store).unwrap();
    let bad = store.join(format!("{ID}.json"));
    fs::write(&bad, b"{").unwrap();
    let gate = t.docs().gate();
    let loaded = crate::path_gate::top_level(crate::path_gate::moves::load(
        tenant,
        ws,
        gate.test_generation(),
    ))
    .await;
    assert!(!loaded);
    assert!(gate.filter.unreadable());
    assert_eq!(tenant.recovery.notices().len(), 1);
    for wire in BOTH {
        t.expect(wire, first(), "path-busy").await;
    }
    crate::path_gate::top_level(tenant.recovery.tick(tenant)).await;
    assert!(gate.filter.unreadable());
    fs::remove_file(bad).unwrap();
    crate::path_gate::top_level(tenant.recovery.tick(tenant)).await;
    assert!(!gate.filter.unreadable());
    assert!(tenant.recovery.notices().is_empty());
    assert!(t.docs().get("a.md").is_none());
    let _peer = t.peer().await;
    assert_eq!(t.note().attach_count(), 1);
}

#[tokio::test]
async fn an_incomplete_inventory_does_not_block_a_cold_attach_without_a_departure() {
    for wire in BOTH {
        let t = Tenant::serve_note().await;
        let lineage = t
            .workspace
            .editor_sessions()
            .unwrap()
            .root()
            .join("lineage");
        fs::create_dir_all(&lineage).unwrap();
        fs::write(lineage.join("stray"), "unlisted").unwrap();
        t.expect(wire, at(ID, 0, NOTE), "snapshot").await;
    }
}

//! A copy between staging an image and switching its selector must still
//! replay the previous generation. After the switch only the suffix may
//! be lost while the cache catches up.

use super::*;
use serde_json::json;

const DOC: &str = "cuts.md";
const RECORD: &str = "v1/documents/cuts.md.json";
const JOURNAL: &str = "v1/documents/cuts.md.journal";
const TAIL: &str = "lineage/f/cuts.md/tail";
const V: u64 = 2;
const H: u64 = 513;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Point {
    BeforeImage,
    Staged,
    BeforeRecord,
    RecordSynced,
    BeforeAppend,
    Appended,
    BeforeFile,
    Renamed,
    BeforeUnlink,
    Unlinked,
    BeforeCache,
    Cached,
}
use Point::*;

/// Copy synchronously at the seam. Only open the copies after the writer
/// finishes, so no loader or repair can change a later cut.
async fn copies(
    fx: &Arc<Fixture>,
    expected: &[Point],
    operation: impl std::future::Future<Output = ()>,
) -> Vec<(Point, Fixture)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let store = Arc::clone(fx);
    let send = tx.clone();
    let unlink = AtomicBool::new(false);
    let _stages = stages::observe(move |at, name, stage| {
        if at != store.workspace.paths().editor_sessions {
            return Ok(());
        }
        let point = match (name, stage) {
            ("lineage/f/cuts.md/record", Stage::PublishStart) => BeforeImage,
            ("lineage/f/cuts.md/record", Stage::PublishEnd) => Staged,
            (RECORD, Stage::PublishStart) => BeforeRecord,
            (RECORD, Stage::PublishEnd) => RecordSynced,
            (JOURNAL, Stage::AppendWrite) => BeforeAppend,
            (JOURNAL, Stage::AppendSync) => Appended,
            (RECORD, Stage::Unlink) => {
                unlink.store(true, Ordering::SeqCst);
                BeforeUnlink
            }
            ("v1/documents", Stage::UnlinkDirSync) if unlink.swap(false, Ordering::SeqCst) => {
                Unlinked
            }
            (TAIL, Stage::CacheRename) => BeforeCache,
            (TAIL, Stage::CacheEnd) => Cached,
            _ => return Ok(()),
        };
        send.send((point, crashed_copy(&store))).unwrap();
        Ok(())
    });
    let file = Arc::clone(fx);
    let root = durability_hooks::node(fx.root.path()).unwrap();
    let renamed = AtomicBool::new(false);
    let _writes = durability_hooks::observe(move |op| {
        let point = match op {
            WriterOp::Publish { dir, leaf } if *dir == root && leaf == DOC => {
                renamed.store(true, Ordering::SeqCst);
                BeforeFile
            }
            WriterOp::SyncDir(node) if *node == root && renamed.swap(false, Ordering::SeqCst) => {
                Renamed
            }
            _ => return Ok(()),
        };
        tx.send((point, crashed_copy(&file))).unwrap();
        Ok(())
    });
    tokio::time::timeout(OP_BOUND, operation).await.unwrap();
    let cuts: Vec<_> = rx.try_iter().collect();
    assert_eq!(cuts.iter().map(|(p, _)| *p).collect::<Vec<_>>(), expected);
    cuts
}

fn text(version: u64) -> &'static str {
    match version {
        0 => "a",
        1 => "ab",
        V..H => "abc",
        H => "abcd",
        _ => unreachable!(),
    }
}

// The batch up to H includes 510 retains, evicting just the first update.
// Sequence numbers differ from versions to expose a mislabelled receipt.
fn updates(base: u64, head: u64) -> Vec<WireUpdate> {
    (base + 1..=head)
        .map(|v| WireUpdate {
            client_id: "page".into(),
            seq: Some(json!(v + 10)),
            changes: changes::replace_diff(text(v - 1), text(v)),
        })
        .collect()
}

fn frame(rx: &mut mpsc::UnboundedReceiver<OutItem>) -> Value {
    let OutItem::Frame(raw) = rx.try_recv().unwrap() else {
        panic!("unexpected terminal frame");
    };
    serde_json::from_str(&raw).unwrap()
}

struct Client {
    handle: DocAttachHandle,
    rx: mpsc::UnboundedReceiver<OutItem>,
}

impl Client {
    async fn open(fx: &Fixture, from: Option<(&str, u64)>) -> (Self, Value) {
        fx.registry.test_set_push_deadline(PUSH_DEADLINE);
        let resume = from.map(|(epoch, version)| Resume {
            version,
            epoch: Some(epoch),
        });
        let hash = from.map(|(_, v)| journal::sha256_hex(text(v).as_bytes()));
        let mut handle = fx
            .registry
            .attach_wire(
                &fx.workspace,
                DOC,
                "window",
                resume,
                Some("page"),
                hash.as_deref(),
                false,
            )
            .await
            .unwrap();
        let mut rx = handle.take_items();
        let answer = frame(&mut rx);
        (Self { handle, rx }, answer)
    }

    async fn push(&mut self, fx: &Fixture, base: u64, head: u64, accepted: bool) {
        let epoch = self.handle.session().epoch();
        let batch = updates(base, head);
        self.handle
            .push_wire_at(
                Instant::now(),
                Ok(&fx.workspace),
                base,
                Some(&epoch),
                batch.clone(),
            )
            .await
            .unwrap();
        let first = frame(&mut self.rx);
        if accepted {
            assert_eq!(
                first,
                json!({"type":"updates","version":base,"epoch":epoch,"updates":batch})
            );
            assert_eq!(
                frame(&mut self.rx),
                json!({"type":"push-ok","version":head,"epoch":epoch})
            );
        } else {
            assert_eq!(first["type"], "push-failed");
            assert_eq!(first["version"], base);
        }
    }
}

fn tail(fx: &Fixture) -> Vec<u8> {
    std::fs::read(fx.workspace.paths().editor_sessions.join(TAIL)).unwrap()
}

async fn with_journal() -> (Arc<Fixture>, Client, Vec<u8>) {
    let fx = Arc::new(fixture(&[(DOC, text(0))]));
    let (mut client, _) = Client::open(&fx, None).await;
    client.push(&fx, 0, 1, true).await;
    let cache = tail(&fx);
    client.push(&fx, 1, V, true).await;
    assert_eq!(tail(&fx), cache);
    (fx, client, cache)
}

/// Before a flush's selector switch a restart recognizes a published
/// target from the journal. Only settlement may give it a checkpoint.
async fn restart(copy: &Fixture, epoch: &str, head: u64, base: u64, disk: u64, checkpoint: u64) {
    assert_eq!(copy.workspace.read_text(DOC).unwrap(), text(disk));
    let (page, snapshot) = Client::open(copy, None).await;
    assert_eq!(snapshot["doc"], text(head));
    assert_eq!(snapshot["version"], head);
    assert_eq!(snapshot["conflicted"], false);
    assert_eq!(snapshot["dirty"], head != checkpoint);
    if head == 0 {
        assert_ne!(snapshot["epoch"], epoch);
        assert_eq!(snapshot["landed"], 0);
        return;
    }
    assert_eq!(snapshot["epoch"], epoch);
    assert_eq!(snapshot["landed"], head + 10);
    let session = page.handle.session();
    let pending = checkpoint != disk;
    {
        let st = session.lock_state();
        let proof = st.image.checkpoint.as_ref().unwrap();
        assert_eq!(proof.version, Some(checkpoint));
        assert!(proof.matches(text(checkpoint).as_bytes()));
        assert_eq!(st.intent_outstanding, pending);
        assert_eq!(st.image.receipts["page"].last_version, head);
        assert_eq!(st.tail.base, base);
    }
    for v in [base, head] {
        let (_, answer) = Client::open(copy, Some((epoch, v))).await;
        assert_eq!(
            answer,
            json!({"type":"updates","version":v,"epoch":epoch,"updates":updates(v, head)})
        );
    }
    if base > 0 {
        let (_, gap) = Client::open(copy, Some((epoch, 0))).await;
        assert_eq!(gap["reset"], "gap");
        assert_eq!(gap["landed"], head + 10);
    }
    if pending {
        assert_eq!(
            settle_session(session, &copy.workspace, &copy.self_writes).await,
            Settle::Published {
                version: V,
                overwrite: false,
                owed: false,
                fanned: true
            }
        );
        let st = session.lock_state();
        assert_eq!(st.image.version, head);
        assert_eq!(st.text, text(head));
        assert_eq!(st.image.checkpoint.as_ref().unwrap().version, Some(V));
        assert_eq!(st.session_state.is_dirty(), head > V);
    }
}

#[tokio::test]
async fn first_generation_needs_its_record_before_a_restart_can_serve_it() {
    let fx = Arc::new(fixture(&[(DOC, text(0))]));
    let (mut page, _) = Client::open(&fx, None).await;
    let epoch = page.handle.session().epoch();
    let expected = [
        BeforeImage,
        Staged,
        BeforeRecord,
        RecordSynced,
        BeforeCache,
        Cached,
    ];
    let cuts = copies(&fx, &expected, page.push(&fx, 0, 1, true)).await;
    for (point, copy) in cuts {
        let (head, base) = match point {
            RecordSynced | BeforeCache => (1, 1),
            Cached => (1, 0),
            _ => (0, 0),
        };
        restart(&copy, &epoch, head, base, 0, 0).await;
    }
}

#[tokio::test]
async fn an_append_echo_preserves_the_record_cache_and_replays_without_it() {
    let (source, mut page, cache) = with_journal().await;
    let epoch = page.handle.session().epoch();
    page.push(&source, V, V + 1, true).await;
    assert_eq!(tail(&source), cache);
    let charged = source.registry.histories.charged_tail_bytes(DOC);
    assert_eq!(charged, cache.len() as u64);
    restart(&crashed_copy(&source), &epoch, V + 1, 0, 0, 0).await;
    let copy = crashed_copy(&source);
    let store = copy.workspace.editor_sessions().unwrap();
    assert!(matches!(
        store.remove_reported(TAIL),
        chan_workspace::sidecar_store::Outcome::Done(())
    ));
    restart(&copy, &epoch, V + 1, 1, 0, 0).await;
}

#[tokio::test]
async fn full_record_switch_selects_only_the_named_generation() {
    let (source, page, cache) = with_journal().await;
    let epoch = page.handle.session().epoch();
    // The first push after restart must replace a foreign journal. Its
    // predecessor includes both a cached edit and a journal-only edit.
    for accepted in [false, true] {
        let fx = Arc::new(crashed_copy(&source));
        let (mut page, snapshot) = Client::open(&fx, None).await;
        assert_eq!(snapshot["landed"], V + 10);
        let root = fx.workspace.paths().editor_sessions.clone();
        let _fault = stages::observe(move |at, name, stage| {
            if !accepted && at == root && name == RECORD && stage == Stage::PublishStart {
                return Err(std::io::Error::other("refuse record publication"));
            }
            Ok(())
        });
        let mut expected = vec![BeforeImage, Staged, BeforeRecord];
        if accepted {
            expected.extend([RecordSynced, BeforeCache, Cached]);
        }
        let cuts = copies(&fx, &expected, page.push(&fx, V, H, accepted)).await;
        for (point, copy) in cuts {
            if point != Cached {
                assert_eq!(tail(&copy), cache, "{point:?}");
            }
            let (head, base) = match point {
                RecordSynced | BeforeCache => (H, H),
                Cached => (H, 1),
                _ => (V, 0),
            };
            restart(&copy, &epoch, head, base, 0, 0).await;
        }
        if !accepted {
            assert_eq!(tail(&fx), cache);
            restart(&crashed_copy(&fx), &epoch, V, 0, 0, 0).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flush_switch_checkpoints_only_the_published_version() {
    for advance in [false, true] {
        let (fx, mut page, cache) = with_journal().await;
        let session = Arc::clone(page.handle.session());
        let epoch = session.epoch();
        let mut expected = vec![BeforeAppend, Appended, BeforeFile, Renamed];
        if advance {
            expected.extend([BeforeAppend, Appended]);
        }
        expected.extend([BeforeImage, Staged]);
        if advance {
            expected.extend([BeforeRecord, RecordSynced]);
        } else {
            expected.extend([BeforeUnlink, Unlinked]);
        }
        expected.extend([BeforeCache, Cached]);
        let cuts = copies(&fx, &expected, async {
            let (held, gate) = HeldWrite::new();
            session.test_hold_in_next_write(gate);
            let ws = Arc::clone(&fx.workspace);
            let flush =
                tokio::spawn(async move { flush_session(&session, &ws, &SelfWrites::new()).await });
            assert!(held.entered());
            if advance {
                page.push(&fx, V, H, true).await;
            }
            assert!(held.release_and_end());
            assert!(flush.await.unwrap());
        })
        .await;
        let mut disk = 0;
        let mut checkpoint = 0;
        let mut head = V;
        let mut base = 0;
        for (point, copy) in cuts {
            if point != Cached {
                assert_eq!(tail(&copy), cache, "{point:?}");
            }
            match point {
                BeforeFile => {
                    let bytes = std::fs::read(copy.workspace.paths().editor_sessions.join(JOURNAL))
                        .unwrap();
                    let walk = chan_workspace::journal_frames::walk(&bytes);
                    let last: Value =
                        serde_json::from_slice(walk.payloads.last().unwrap()).unwrap();
                    assert_eq!(last["k"], "intent");
                    assert_eq!(
                        serde_json::from_value::<journal::Intent>(last).unwrap(),
                        journal::Intent::of(V, text(V))
                    );
                }
                Renamed => disk = V,
                Appended if disk == V => {
                    head = H;
                    base = 1;
                }
                RecordSynced | Unlinked => {
                    checkpoint = V;
                    base = head;
                }
                Cached => base = u64::from(advance),
                _ => {}
            }
            restart(&copy, &epoch, head, base, disk, checkpoint).await;
        }
    }
}

//! Server half of the shared page transcripts. The transport is in memory
//! so each step can drain its attachment without a quiet-period heuristic.
//! The query decoder, upgraded socket, GET, registry and store are real.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{bail, ensure, Context as _, Result};
use axum::body::Body;
use axum::extract::{ws::Message, Query};
use axum::http::{Request, StatusCode};
use chan_workspace::sidecar_store::StrictRead;
use chan_workspace::{Library, WatchEvent, WatchKind, WorkspaceGeneration};
use futures::{Sink, Stream};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tower::ServiceExt;

use super::tests::{crashed_copy, fixture, Fixture};
use super::{attach_load, changes::ChangeSetJson, flush_session, lineage, recovery};
use crate::path_gate::session::doc::{schedule_ws, DocQuery, CAPS};
use crate::state::{test_support::workspace_app_state, AppState};

const FIXTURE: &[u8] = include_bytes!("../../../../fixtures/doc-schedules/schedules.json");
const IGNORE: [&str; 4] = ["cursor", "cursor-gone", "flush", "conflict"];
const WAIT: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Book {
    format: String,
    schedules: Vec<Schedule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Schedule {
    name: String,
    covers: Vec<String>,
    files: BTreeMap<String, String>,
    ignore: Vec<String>,
    steps: Vec<Value>,
}

/// The `hello` every document socket of this server opens with, from the
/// capabilities the route sends.
fn production_hello() -> Value {
    json!({"type": "hello", "caps": CAPS})
}

/// A server `hello` as the page received it, compared whole with the one the
/// fixture lists: a capability missing, an extra one or another order fails.
fn check_hello(want: &Value, got: &Value) -> Result<()> {
    ensure!(got == want, "hello expected {want}, got {got}");
    Ok(())
}

fn fields(value: &Value, required: &[&str], optional: &[&str]) -> Result<()> {
    let obj = value.as_object().context("expected object")?;
    for key in required {
        ensure!(obj.contains_key(*key), "missing field {key}");
    }
    for key in obj.keys() {
        ensure!(
            required.contains(&key.as_str()) || optional.contains(&key.as_str()),
            "unknown field {key}"
        );
    }
    Ok(())
}

fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .with_context(|| format!("expected string in {key}"))
}

fn kind(step: &Value) -> Result<&'static str> {
    // A peer step contains a send too. Check the allowed fields of the
    // selected operation so no second operation can disappear into it.
    let forms: &[(&str, &[&str], &[&str])] = &[
        ("load", &["page", "client", "load"], &[]),
        ("attach", &["page", "attach"], &["raw"]),
        ("peer", &["peer", "path", "send"], &[]),
        ("send", &["page", "send"], &["drop"]),
        (
            "server",
            &["server", "frame"],
            &["drop", "absent", "corrupt"],
        ),
        ("fault", &["fault", "frame"], &[]),
        ("edit", &["page", "edit"], &[]),
        ("detach", &["page", "detach"], &[]),
        ("save", &["page", "save"], &[]),
        ("restore", &["page", "restore", "client"], &[]),
        ("choose", &["page", "choose"], &["notChosen"]),
        ("sync404", &["page", "sync404"], &[]),
        ("event", &["event"], &["path", "text", "client", "slot"]),
        ("expect", &["expect"], &[]),
    ];
    for &(name, required, optional) in forms {
        if step.get(name).is_some() {
            fields(step, required, optional)?;
            for key in [
                "page",
                "client",
                "path",
                "server",
                "fault",
                "peer",
                "slot",
                "notChosen",
            ] {
                if step.get(key).is_some() {
                    string(step, key)?;
                }
            }
            // An ignored WS time hint can otherwise conceal a broken
            // placeholder even when every resulting frame is correct.
            let payload = match name {
                "peer" => &step["send"],
                "server" | "fault" => &step["frame"],
                "expect" => &step["expect"]["server"],
                _ => &step[name],
            };
            for (key, prefix) in [
                ("epoch", "@L"),
                ("authority_epoch", "@L"),
                ("mtime_ns", "@T"),
            ] {
                if let Some(value) = payload.get(key) {
                    ensure!(
                        value
                            .as_str()
                            .is_some_and(|s| placeholder(s) && s.starts_with(prefix)),
                        "bad placeholder for {key}"
                    );
                }
            }
            return Ok(name);
        }
    }
    bail!("unknown operation {step}")
}

impl Book {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.format.is_empty() && self.schedules.len() == 68,
            "expected 68 schedules"
        );
        let mut names = BTreeSet::new();
        let mut hellos = 0;
        let mut faults = BTreeMap::new();
        let mut events = BTreeMap::new();
        for case in &self.schedules {
            let name = case.name.as_str();
            ensure!(
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    && names.insert(name),
                "invalid or duplicate schedule {name}"
            );
            ensure!(
                !case.covers.is_empty()
                    && !case.files.is_empty()
                    && !case.steps.is_empty()
                    && case.ignore == IGNORE,
                "invalid schedule {name}"
            );
            for (i, step) in case.steps.iter().enumerate() {
                match kind(step).with_context(|| format!("{name} step {i}"))? {
                    "event" => *events.entry(string(step, "event")?).or_insert(0) += 1,
                    "server" if step["frame"]["type"] == "hello" => {
                        ensure!(
                            step["frame"] == production_hello(),
                            "{name} step {i} fixture hello.caps"
                        );
                        hellos += 1;
                    }
                    "fault" if step["frame"]["type"] == "hello" => {
                        ensure!(
                            faults.insert(name, step["frame"].clone()).is_none(),
                            "duplicate fault hello"
                        );
                    }
                    _ => {}
                }
            }
            check_evictions(case).with_context(|| name.to_owned())?;
        }
        ensure!(hellos == 135, "expected 135 server hellos");
        ensure!(
            faults
                == BTreeMap::from([
                    (
                        "stop-hello-without-caps-then-older-snapshot",
                        json!({"type":"hello"})
                    ),
                    (
                        "stop-sync-route-404",
                        json!({"type":"hello","caps":["lineage"]})
                    ),
                    ("reset-row1-crlf-snapshot", json!({"type":"hello"})),
                ]),
            "wrong fault hellos"
        );
        ensure!(
            events
                == BTreeMap::from([
                    ("restart", 1),
                    ("crash", 1),
                    ("reap", 6),
                    ("disk-write", 27),
                    ("store-save", 7),
                    ("rewind", 7),
                    ("drop-lineage", 6),
                    ("evict-receipt", 2),
                ]),
            "unexpected server events {events:?}"
        );
        Ok(())
    }
}

/// The events that end, replace or copy the registry's memory state, which
/// an eviction no push has recorded does not survive.
const UNRECORDED: [&str; 6] = [
    "restart",
    "crash",
    "reap",
    "rewind",
    "store-save",
    "drop-lineage",
];

/// The `evict-receipt` event evicts in memory alone, where production evicts
/// inside a push's record step, so a schedule records each eviction with a
/// push before any event of [`UNRECORDED`] and before it ends. A push is a
/// peer step, or a send step the page does not drop, whose frame is a
/// `push`. The event names no path and the runner evicts from the only
/// session, so an evicting schedule has one file, which every push is to.
fn check_evictions(case: &Schedule) -> Result<()> {
    let mut unrecorded = None;
    for (i, step) in case.steps.iter().enumerate() {
        let event = step.get("event").and_then(Value::as_str);
        if event == Some("evict-receipt") {
            ensure!(
                case.files.len() == 1,
                "evict-receipt in a schedule of {} files",
                case.files.len()
            );
            unrecorded.get_or_insert(i);
        } else if step["send"]["type"] == "push" && step.get("drop").is_none() {
            unrecorded = None;
        } else if let (Some(at), Some(event)) =
            (unrecorded, event.filter(|e| UNRECORDED.contains(e)))
        {
            bail!(
                "evict-receipt at step {at} is not recorded by a push before {event} at step {i}"
            );
        }
    }
    if let Some(at) = unrecorded {
        bail!("evict-receipt at step {at} is not recorded by a push before the schedule ends");
    }
    Ok(())
}

#[derive(Default)]
struct Bindings(BTreeMap<String, String>);

fn placeholder(s: &str) -> bool {
    matches!(s.as_bytes(), [b'@', b'L' | b'T', b'0'..=b'9', rest @ ..] if rest.iter().all(u8::is_ascii_digit))
}

impl Bindings {
    fn expand(&self, value: &mut Value) -> Result<()> {
        match value {
            Value::String(s) if placeholder(s) => {
                *s = self
                    .0
                    .get(s)
                    .with_context(|| format!("unbound placeholder {s}"))?
                    .clone();
            }
            Value::Object(map) => {
                for v in map.values_mut() {
                    self.expand(v)?;
                }
            }
            Value::Array(list) => {
                for v in list {
                    self.expand(v)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn compare(&mut self, want: &Value, got: &Value, absent: &[String]) -> Result<()> {
        for key in absent {
            ensure!(got.get(key).is_none(), "expected {key} absent");
        }
        for (key, expected) in want.as_object().context("expected fields")? {
            let actual = got.get(key).with_context(|| format!("missing {key}"))?;
            if let Some(name) = expected.as_str().filter(|s| placeholder(s)) {
                let value = actual.as_str().context("placeholder requires a string")?;
                let valid = match key.as_str() {
                    "epoch" | "authority_epoch" => name.starts_with("@L") && !value.is_empty(),
                    "mtime_ns" => {
                        name.starts_with("@T") && value.parse::<i64>().is_ok_and(|n| n >= 0)
                    }
                    _ => false,
                };
                ensure!(valid, "invalid {key} placeholder {name} for {value}");
                if !self.0.contains_key(name) {
                    ensure!(
                        !self.0.values().any(|v| v == value),
                        "aliased placeholder {name}"
                    );
                    self.0.insert(name.to_owned(), value.to_owned());
                }
            }
            let mut expected = expected.clone();
            self.expand(&mut expected)?;
            ensure!(
                actual == &expected,
                "{key} expected {expected}, got {actual}"
            );
        }
        Ok(())
    }
}

// The route polls its input again only after attaching or settling its
// push. With an always-ready sink it also drains every queued outbound item
// before yielding. A fresh pump after a peer step observes that fan-out.
#[derive(Default)]
struct Output {
    reading: bool,
    frames: VecDeque<Message>,
}

struct Pipe {
    input: mpsc::UnboundedReceiver<Message>,
    output: Rc<RefCell<Output>>,
}

impl Stream for Pipe {
    type Item = Result<Message, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let incoming = self.input.poll_recv(cx);
        self.output.borrow_mut().reading = incoming.is_pending();
        incoming.map(|m| m.map(Ok))
    }
}

impl Sink<Message> for Pipe {
    type Error = axum::Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        self.output.borrow_mut().frames.push_back(item);
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
}

struct Socket {
    input: mpsc::UnboundedSender<Message>,
    output: Rc<RefCell<Output>>,
    route: Pin<Box<dyn Future<Output = ()>>>,
    ended: bool,
}

impl Socket {
    async fn open(state: &Arc<AppState>, path: &str, page: &str, query: &Value) -> Result<Self> {
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        form.append_pair("path", path).append_pair("w", page);
        for (k, v) in query.as_object().context("attach query")? {
            match v {
                Value::String(s) => form.append_pair(k, s),
                Value::Number(n) => form.append_pair(k, &n.to_string()),
                _ => bail!("unexpected query value {k}"),
            };
        }
        let uri = format!("/api/doc/ws?{}", form.finish()).parse()?;
        let Query(query) = Query::<DocQuery>::try_from_uri(&uri)?;
        let (input, rx) = mpsc::unbounded_channel();
        let output = Rc::new(RefCell::new(Output::default()));
        let pipe = Pipe {
            input: rx,
            output: output.clone(),
        };
        let route = schedule_ws(pipe, state.clone(), query);
        let mut socket = Self {
            input,
            output,
            route: Box::pin(tokio::task::unconstrained(route)),
            ended: false,
        };
        socket.pump().await;
        // Nothing, even an ignored cursor, can precede hello.
        let opening = socket.output.borrow().frames.front().cloned();
        let Some(Message::Text(text)) = opening else {
            bail!("missing opening hello")
        };
        let hello: Value = serde_json::from_str(&text)?;
        ensure!(hello == production_hello(), "production hello {hello}");
        Ok(socket)
    }

    async fn pump(&mut self) {
        if self.ended {
            return;
        }
        poll_fn(|cx| {
            self.output.borrow_mut().reading = false;
            self.ended = self.route.as_mut().poll(cx).is_ready();
            if self.ended || self.output.borrow().reading {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    async fn send(&mut self, push: &Value) -> Result<()> {
        ensure!(!self.ended, "send on closed socket");
        self.input.send(Message::text(push.to_string()))?;
        self.pump().await;
        Ok(())
    }

    fn take(&self) -> Result<Option<Value>> {
        while let Some(msg) = self.output.borrow_mut().frames.pop_front() {
            let Message::Text(text) = msg else {
                bail!("unexpected message {msg:?}")
            };
            let frame: Value = serde_json::from_str(&text)?;
            if !IGNORE.contains(&string(&frame, "type")?) {
                return Ok(Some(frame));
            }
        }
        Ok(None)
    }

    async fn next(&mut self) -> Result<Value> {
        self.pump().await;
        self.take()?.context("missing server frame")
    }

    fn closed(&self, reason: &str) -> Result<()> {
        let mut output = self.output.borrow_mut();
        let Some(Message::Close(Some(close))) = output.frames.pop_front() else {
            bail!("error missing policy close")
        };
        ensure!(
            close.code == 1008 && close.reason.as_str() == reason,
            "wrong error close {close:?}"
        );
        ensure!(
            self.ended && output.frames.is_empty(),
            "expected exactly one terminal close"
        );
        Ok(())
    }

    async fn finish(mut self) -> Result<()> {
        self.pump().await;
        if let Some(frame) = self.take()? {
            bail!("unmatched server frame {frame}")
        }
        ensure!(!self.ended, "unexpected socket end");
        Ok(())
    }
}

fn check_query(query: &Value, raw: Option<&Value>) -> Result<()> {
    fields(
        query,
        &["client"],
        &["epoch", "version", "base_sha256", "snapshot", "mtime_ns"],
    )?;
    ensure!(
        lineage::valid_client(string(query, "client")?),
        "invalid client"
    );
    let named = query.get("epoch").is_some();
    ensure!(named == query.get("version").is_some(), "partial base");
    if named {
        ensure!(
            query["epoch"].is_string()
                && query["version"].is_u64()
                && query.get("mtime_ns").is_none(),
            "invalid base"
        );
    }
    if let Some(time) = query.get("mtime_ns") {
        ensure!(time.is_string(), "invalid mtime_ns");
    }
    if let Some(snapshot) = query.get("snapshot") {
        ensure!(snapshot == 1, "invalid snapshot request");
    }
    let hash = query.get("base_sha256");
    let valid = hash
        .and_then(Value::as_str)
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
    if let Some(raw) = raw {
        ensure!(
            raw == true && named && !valid,
            "raw attach needs a missing or malformed hash"
        );
    } else {
        ensure!(
            if named { valid } else { hash.is_none() },
            "invalid base hash"
        );
    }
    Ok(())
}

fn check_push(push: &Value, peer: Option<&str>) -> Result<()> {
    fields(push, &["type", "version", "epoch", "updates"], &[])?;
    ensure!(
        push["type"] == "push" && push["version"].is_u64() && push["epoch"].is_string(),
        "invalid push"
    );
    let updates = push["updates"].as_array().context("updates array")?;
    let first = updates.first().context("empty push")?;
    let id = peer.unwrap_or(string(first, "clientID")?);
    let start = first["seq"].as_u64().context("first seq")?;
    ensure!(
        start > 0 && start <= lineage::MAX_VERSION,
        "invalid first seq"
    );
    for (i, update) in updates.iter().enumerate() {
        fields(update, &["changes", "clientID", "seq"], &[])?;
        let seq = start + i as u64;
        ensure!(
            update["clientID"] == id && seq <= lineage::MAX_VERSION && update["seq"] == seq,
            "invalid push entry {i}"
        );
        serde_json::from_value::<ChangeSetJson>(update["changes"].clone())?;
    }
    Ok(())
}

/// The keys a fixture's server frame of type `kind` names, from the wire
/// shape of `ServerFrame` in `path_gate/session/doc.rs`: those every such
/// frame names, then those it may name. The runner compares a frame on the
/// keys it names alone, so a wire key outside the first list is optional.
fn frame_keys(kind: &str) -> Result<(&'static [&'static str], &'static [&'static str])> {
    let keys: (&'static [&'static str], &'static [&'static str]) = match kind {
        "snapshot" => (
            &["type", "doc", "epoch", "version", "reset", "landed"],
            &[
                "path",
                "dirty",
                "conflicted",
                "conflict_disk_mtime_ns",
                "conflict_disk_side",
                "mtime_ns",
                "size",
                "cursors",
            ],
        ),
        "updates" => (&["type", "epoch", "version", "updates"], &[]),
        "push-ok" | "push-stale" => (&["type", "epoch", "version"], &[]),
        "hello" => (&["type", "caps"], &[]),
        "moved" => (&["type", "from", "to", "epoch", "intent_id", "done"], &[]),
        "error" => (&["type", "reason"], &["message"]),
        other => bail!("unexpected server frame {other}"),
    };
    Ok(keys)
}

fn check_frame(frame: &Value) -> Result<()> {
    let kind = string(frame, "type")?;
    let (required, optional) = frame_keys(kind)?;
    fields(frame, required, optional)?;
    if kind == "moved" {
        for key in ["from", "to", "epoch", "intent_id"] {
            string(frame, key)?;
        }
        ensure!(frame["done"].is_boolean(), "invalid moved flag");
    }
    if kind == "snapshot" {
        ensure!(
            matches!(
                string(frame, "reset")?,
                "gap" | "lineage" | "first" | "lost"
            ),
            "invalid reset"
        );
        if frame["reset"] == "lost" {
            ensure!(
                frame["landed"] == "unknown" && frame["version"] == 0,
                "invalid lost"
            );
        }
    }
    Ok(())
}

/// A fault frame stands for one a faulty server sends: it may omit any key
/// of its type, even one every real frame of the type names, as the fault
/// hellos `Book::validate` pins do, but it names no key the type lacks.
fn check_fault_frame(frame: &Value) -> Result<()> {
    let (required, optional) = frame_keys(string(frame, "type")?)?;
    let known: Vec<&str> = required.iter().chain(optional).copied().collect();
    fields(frame, &["type"], &known)
}

fn app(fx: &Fixture) -> Result<Arc<AppState>> {
    let library = Library::open_at(fx._cfg.path().join("config.toml"))?;
    let mut state = workspace_app_state(library, fx.root.path().to_owned(), fx.workspace.clone());
    // The routes read the document registry through the tenant, so it holds
    // the fixture's.
    state.workspace = state.workspace.test_with_docs(fx.registry.clone());
    Ok(Arc::new(state))
}

fn backup(fx: &Fixture, case: &Schedule) -> Result<Fixture> {
    let copy = crashed_copy(fx);
    // A backup includes the token paired with the file bytes. A new
    // workspace root also isolates process-local marks across a crash.
    for path in case.files.keys() {
        let time = fx.root.path().join(path).metadata()?.modified()?;
        File::options()
            .write(true)
            .open(copy.root.path().join(path))?
            .set_modified(time)?;
    }
    Ok(copy)
}

struct Run {
    sockets: BTreeMap<String, Socket>,
    state: Arc<AppState>,
    fx: Fixture,
    pages: BTreeMap<String, String>,
    copies: BTreeMap<String, String>,
    stores: BTreeMap<String, Fixture>,
    bindings: Bindings,
    /// The server hellos checked whole so far.
    hellos: usize,
}

impl Run {
    async fn start(case: &Schedule) -> Result<Self> {
        let files: Vec<_> = case
            .files
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect();
        let fx = fixture(&files);
        for path in case.files.keys() {
            let load = case
                .steps
                .iter()
                .find(|s| s["load"]["path"] == path.as_str());
            if load.is_some_and(|s| s["load"].get("mtime_ns").is_none()) {
                File::options()
                    .write(true)
                    .open(fx.root.path().join(path))?
                    .set_modified(UNIX_EPOCH - Duration::from_secs(86400))?;
            }
        }
        fx.registry.load_recoveries(&fx.workspace).await;
        Ok(Self {
            sockets: BTreeMap::new(),
            state: app(&fx)?,
            fx,
            pages: BTreeMap::new(),
            copies: BTreeMap::new(),
            stores: BTreeMap::new(),
            bindings: Bindings::default(),
            hellos: 0,
        })
    }

    async fn load(&mut self, page: &str, load: &Value) -> Result<()> {
        fields(
            load,
            &["path", "content", "authority_version", "max_editable_bytes"],
            &["authority_epoch", "mtime_ns"],
        )?;
        ensure!(load["max_editable_bytes"] == 2097152, "invalid load limit");
        ensure!(
            load["authority_version"].is_null() == load.get("authority_epoch").is_none(),
            "incomplete authority pair"
        );
        let path = string(load, "path")?;
        let request = Request::get(format!("/api/fs/{path}")).body(Body::empty())?;
        let response = crate::router(self.state.clone()).oneshot(request).await?;
        ensure!(
            response.status() == StatusCode::OK,
            "GET {path} status {}",
            response.status()
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        let got: Value = serde_json::from_slice(&body)?;
        let absent = ["authority_epoch", "mtime_ns"]
            .into_iter()
            .filter(|k| load.get(*k).is_none())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        self.bindings.compare(load, &got, &absent)?;
        ensure!(
            self.pages
                .insert(page.to_owned(), path.to_owned())
                .is_none(),
            "duplicate page load"
        );
        Ok(())
    }

    async fn event(&mut self, step: &Value, case: &Schedule) -> Result<()> {
        let fx = &self.fx;
        let registry = &fx.registry;
        let workspace = &fx.workspace;
        match string(step, "event")? {
            "disk-write" => {
                fields(step, &["event", "path", "text"], &[])?;
                let path = string(step, "path")?;
                workspace.write_text(path, string(step, "text")?)?;
                registry
                    .reconcile_event(
                        workspace,
                        WatchEvent::file(WatchKind::Modified, path, WorkspaceGeneration::default()),
                    )
                    .await;
            }
            "reap" => {
                fields(step, &["event", "path"], &[])?;
                let path = string(step, "path")?;
                let session = registry.get(path).context("reap requires a session")?;
                ensure!(session.attach_count() == 0, "reap of attached path");
                ensure!(
                    flush_session(&session, workspace, &fx.self_writes).await,
                    "pre-reap flush"
                );
                session.detached_at.store(1, Ordering::Relaxed);
                registry.reap_pass();
                ensure!(registry.get(path).is_none(), "session survived reap");
                let image = session.lock_state().image.clone();
                if image.version != 0 {
                    let store =
                        recovery::existing_store(workspace)?.context("missing store after reap")?;
                    let saved = lineage::Key::new(path)?
                        .read(&store)?
                        .select(lineage::Selector::Clean)
                        .context("missing clean image after reap")?;
                    ensure!(
                        saved.id == image.id && saved.version == image.version,
                        "reap lost the head"
                    );
                }
            }
            "drop-lineage" => {
                fields(step, &["event", "path"], &[])?;
                let path = string(step, "path")?;
                let (_guard, _pin) = registry.pin_path(path).await;
                ensure!(registry.get(path).is_none(), "drop of loaded lineage");
                // An unedited document need never have created a store.
                if let Some(store) = recovery::existing_store(workspace)? {
                    let key = lineage::Key::new(path)?;
                    registry.histories.retire(&store, path)?;
                    ensure!(
                        matches!(key.read(&store)?, lineage::Metadata::Missing)
                            && matches!(store.read_strict(&key.tail, 0)?, StrictRead::Absent),
                        "lineage survived drop"
                    );
                }
            }
            "evict-receipt" => {
                fields(step, &["event", "client"], &[])?;
                let client = string(step, "client")?;
                let sessions = registry.sessions_snapshot();
                let [session] = sessions.as_slice() else {
                    bail!("ambiguous eviction path")
                };
                ensure!(session.attach_count() == 0, "eviction while attached");
                let mut st = session.lock_state();
                ensure!(
                    st.image.receipts.contains_key(client),
                    "missing receipt {client}"
                );
                st.image.evict(client);
            }
            "store-save" => {
                fields(step, &["event", "slot"], &[])?;
                self.stores
                    .insert(string(step, "slot")?.to_owned(), backup(fx, case)?);
            }
            event @ ("rewind" | "restart" | "crash") => {
                ensure!(self.sockets.is_empty(), "{event} with an attached page");
                let before = Arc::downgrade(registry);
                let next = if event == "rewind" {
                    fields(step, &["event", "slot"], &[])?;
                    self.stores
                        .remove(string(step, "slot")?)
                        .context("unknown store slot")?
                } else {
                    fields(step, &["event"], &[])?;
                    if event == "restart" {
                        registry.record_all(workspace).await;
                        let closed = registry
                            .close_all_at_shutdown(
                                Some(workspace),
                                &fx.self_writes,
                                chan_library::StopKind::Exit,
                            )
                            .await;
                        ensure!(closed == Default::default(), "unclean shutdown {closed:?}");
                    }
                    backup(fx, case)?
                };
                self.state = app(&next)?;
                self.fx = next;
                ensure!(before.upgrade().is_none(), "old registry survived {event}");
                self.fx.registry.load_recoveries(&self.fx.workspace).await;
            }
            event => bail!("unknown event {event}"),
        }
        Ok(())
    }

    async fn expect(&self, expect: &Value) -> Result<()> {
        let Some(want) = expect.get("server") else {
            fields(
                expect,
                &["page"],
                &[
                    "text",
                    "synced",
                    "base",
                    "queue",
                    "nextSeq",
                    "held",
                    "attachedClient",
                    "pendingReset",
                    "poisoned",
                    "question",
                    "stopped",
                    "needsReattach",
                    "outcome",
                    "viewChange",
                    "push",
                ],
            )?;
            ensure!(
                self.pages.contains_key(string(expect, "page")?),
                "unknown page"
            );
            if let Some(held) = expect.get("held") {
                for client in held.as_object().context("held clients")?.values() {
                    fields(
                        client,
                        &[],
                        &[
                            "minted",
                            "sentUpTo",
                            "landedUpTo",
                            "landedEpoch",
                            "inherited",
                        ],
                    )?;
                }
            }
            if !expect["question"].is_null() {
                fields(
                    &expect["question"],
                    &[],
                    &["why", "base", "unknownOutcome", "theirs"],
                )?;
            }
            ensure!(expect["push"].is_null(), "expected null push");
            return Ok(());
        };
        fields(expect, &["server"], &[])?;
        fields(
            want,
            &["path", "text", "version", "epoch", "receipts"],
            &["evict_floor"],
        )?;
        let path = string(want, "path")?;
        let registry = &self.fx.registry;
        let session = match registry.get(path) {
            Some(session) => session,
            None => {
                // The load an attach makes (`load_guarded`), kept out of the
                // registry: a session left there would serve the next
                // attach, which then makes no load of its own. The job holds
                // the path's guard and the history pin through the load and
                // lets go of both as it ends. A session holds nothing that
                // writes when dropped, so this one goes with no store write.
                let (guard, pin) = registry.pin_path(path).await;
                let (workspace, at) = (Arc::clone(&self.fx.workspace), path.to_owned());
                let (notices, index) = (Arc::clone(&registry.notices), registry.histories.clone());
                let loaded = tokio::task::spawn_blocking(move || {
                    let loaded = attach_load(&workspace, &at, &notices, &index);
                    drop((guard, pin));
                    loaded
                })
                .await?;
                Arc::new(loaded?)
            }
        };
        let st = session.lock_state();
        let receipts: BTreeMap<_, _> = st.image.receipts.iter().map(|(k, v)| (k, v.seq)).collect();
        let mut got = json!({"path":path,"text":st.text,"epoch":st.image.id,"version":st.image.version,"receipts":receipts});
        if want.get("evict_floor").is_some() {
            got["evict_floor"] = json!(st.image.eviction_floor);
        }
        ensure!(&got == want, "server state expected {want}, got {got}");
        Ok(())
    }

    async fn frame(&mut self, step: &Value) -> Result<()> {
        let page = string(step, "server")?;
        let socket = self
            .sockets
            .get_mut(page)
            .context("frame without an attachment")?;
        let want = &step["frame"];
        check_frame(want)?;
        if let Some(drop) = step.get("drop") {
            ensure!(drop == "reply", "invalid reply drop");
        }
        if let Some(corrupt) = step.get("corrupt") {
            for path in corrupt.as_object().context("corrupt map")?.keys() {
                ensure!(
                    want.pointer(&format!("/{}", path.replace('.', "/")))
                        .is_some(),
                    "invalid corrupt path"
                );
            }
        }
        let absent: Vec<String> = step
            .get("absent")
            .cloned()
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default();
        let got = socket.next().await?;
        if want["type"] == "hello" {
            check_hello(want, &got)?;
            self.hellos += 1;
        } else {
            self.bindings.compare(want, &got, &absent)?;
        }
        if want["type"] == "error" {
            socket.closed(string(want, "reason")?)?;
            self.sockets.remove(page);
        }
        Ok(())
    }

    async fn step(&mut self, case: &Schedule, mut step: Value) -> Result<()> {
        let operation = kind(&step)?;
        if !matches!(operation, "load" | "server") {
            self.bindings.expand(&mut step)?;
        }
        if let Some(path) = step
            .get("path")
            .or_else(|| step["load"].get("path"))
            .or_else(|| step["expect"]["server"].get("path"))
        {
            ensure!(
                case.files.contains_key(path.as_str().context("path")?),
                "unknown path {path}"
            );
        }
        let page = step["page"].as_str().unwrap_or_default();
        if !page.is_empty() && !matches!(operation, "load" | "restore") {
            ensure!(self.pages.contains_key(page), "unknown page {page}");
        }
        match operation {
            "load" => self.load(page, &step["load"]).await?,
            "attach" => {
                check_query(&step["attach"], step.get("raw"))?;
                ensure!(!self.sockets.contains_key(page), "attach over open socket");
                let socket =
                    Socket::open(&self.state, &self.pages[page], page, &step["attach"]).await?;
                self.sockets.insert(page.to_owned(), socket);
            }
            "send" => {
                check_push(&step["send"], None)?;
                let socket = self
                    .sockets
                    .get_mut(page)
                    .context("push without an attachment")?;
                if let Some(drop) = step.get("drop") {
                    ensure!(drop == "before-server", "invalid send drop");
                } else {
                    socket.send(&step["send"]).await?;
                }
            }
            "peer" => {
                let peer = string(&step, "peer")?;
                let push = &step["send"];
                check_push(push, Some(peer))?;
                let mut socket = Socket::open(
                    &self.state,
                    string(&step, "path")?,
                    peer,
                    &json!({"client":peer}),
                )
                .await?;
                ensure!(
                    socket.next().await?["type"] == "hello"
                        && socket.next().await?["type"] == "snapshot",
                    "peer attach"
                );
                socket.send(push).await?;
                let echo = socket.next().await?;
                ensure!(
                    echo["type"] == "updates" && echo["updates"] == push["updates"],
                    "peer echo {echo}"
                );
                ensure!(
                    socket.next().await?["type"] == "push-ok",
                    "peer push refused"
                );
                socket.finish().await?;
            }
            "server" => self.frame(&step).await?,
            "detach" => {
                ensure!(step["detach"] == true, "invalid detach");
                self.sockets
                    .remove(page)
                    .context("detach without socket")?
                    .finish()
                    .await?;
            }
            "save" => {
                self.copies
                    .insert(string(&step, "save")?.to_owned(), self.pages[page].clone());
            }
            "restore" => {
                if let Some(socket) = self.sockets.remove(page) {
                    socket.finish().await?;
                }
                let path = self
                    .copies
                    .get(string(&step, "restore")?)
                    .context("unknown copy slot")?;
                self.pages.insert(page.to_owned(), path.clone());
            }
            "event" => self.event(&step, case).await?,
            "expect" => self.expect(&step["expect"]).await?,
            // The page runner owns the effect of these operations.
            "edit" => {
                serde_json::from_value::<ChangeSetJson>(step["edit"].clone())?;
            }
            "choose" => ensure!(
                matches!(string(&step, "choose")?, "mine" | "theirs"),
                "invalid choice"
            ),
            "sync404" => ensure!(step["sync404"] == true, "invalid sync404"),
            "fault" => {
                ensure!(
                    self.pages.contains_key(string(&step, "fault")?),
                    "unknown fault page"
                );
                check_fault_frame(&step["frame"])?;
            }
            other => bail!("unsupported operation {other}"),
        }
        Ok(())
    }
}

/// Replay `case` against a server of its own: the count of server hellos it
/// checked whole.
async fn replay(case: &Schedule) -> Result<usize> {
    let mut run = Run::start(case).await?;
    for (i, step) in case.steps.iter().enumerate() {
        tokio::time::timeout(WAIT, run.step(case, step.clone()))
            .await
            .with_context(|| format!("step {i} timed out"))?
            .with_context(|| format!("step {i}"))?;
    }
    let hellos = run.hellos;
    for (page, socket) in run.sockets {
        tokio::time::timeout(WAIT, socket.finish())
            .await?
            .with_context(|| format!("unread frames on {page}"))?;
    }
    Ok(hellos)
}

#[tokio::test]
async fn shared_document_schedules() -> Result<()> {
    let book: Book = serde_json::from_slice(FIXTURE)?;
    book.validate()?;
    let mut steps = 0;
    let mut hellos = 0;
    for case in &book.schedules {
        hellos += replay(case).await.with_context(|| case.name.clone())?;
        steps += case.steps.len();
    }
    ensure!(steps == 1296, "unexpected step count {steps}");
    ensure!(
        hellos == 135,
        "expected 135 server hellos checked whole, got {hellos}"
    );
    eprintln!("68 schedules, 1296 steps, 135 server hellos checked whole");
    Ok(())
}

#[test]
fn fixture_rejects_missing_cases_and_changed_hellos() -> Result<()> {
    let mut book: Book = serde_json::from_slice(FIXTURE)?;
    book.validate()?;
    let omitted = book.schedules.pop().unwrap();
    assert!(book
        .validate()
        .unwrap_err()
        .to_string()
        .contains("68 schedules"));
    book.schedules.push(omitted);
    let crash = book
        .schedules
        .iter()
        .position(|case| case.steps.iter().any(|s| s["event"] == "crash"))
        .unwrap();
    let index = book.schedules[crash]
        .steps
        .iter()
        .position(|s| s["event"] == "crash")
        .unwrap();
    book.schedules[crash].steps[index]["event"] = json!("restart");
    assert!(book
        .validate()
        .unwrap_err()
        .to_string()
        .contains("server events"));
    book.schedules[crash].steps[index]["event"] = json!("crash");
    for (kind, why) in [
        ("server", "fixture hello.caps"),
        ("fault", "wrong fault hellos"),
    ] {
        let index = book.schedules[0]
            .steps
            .iter()
            .position(|s| s.get(kind).is_some() && s["frame"]["type"] == "hello")
            .unwrap();
        let frame = book.schedules[0].steps[index]["frame"].clone();
        book.schedules[0].steps[index]["frame"]["caps"] = json!(["durable-ack"]);
        assert!(book.validate().unwrap_err().to_string().contains(why));
        book.schedules[0].steps[index]["frame"] = frame;
    }
    Ok(())
}

/// A server `hello` passes only whole and equal to the one the fixture
/// lists, which `Book::validate` pins to the production one: a hello with a
/// capability missing, an extra one or another order fails the comparison,
/// and a replay whose fixture lists such a hello fails against the server.
#[tokio::test]
async fn a_server_hello_with_another_array_fails_the_runner() -> Result<()> {
    let production = production_hello();
    check_hello(&production, &production)?;
    let others = [
        json!(["durable-ack"]),
        json!(["lineage"]),
        json!([]),
        json!(["durable-ack", "lineage", "settlement"]),
        json!(["lineage", "durable-ack"]),
    ];
    for caps in &others {
        let other = json!({"type": "hello", "caps": caps});
        let Err(err) = check_hello(&production, &other) else {
            bail!("a server hello with caps {caps} passed");
        };
        ensure!(
            err.to_string().contains("hello expected"),
            "unexpected failure {err:#}"
        );
    }
    let mut book: Book = serde_json::from_slice(FIXTURE)?;
    let case = &mut book.schedules[0];
    let at = case
        .steps
        .iter()
        .position(|s| s.get("server").is_some() && s["frame"]["type"] == "hello")
        .context("fixture: a server hello")?;
    for caps in others {
        case.steps[at]["frame"]["caps"] = caps;
        let Err(err) = replay(case).await else {
            bail!(
                "a replay listing a hello with caps {} passed",
                case.steps[at]["frame"]["caps"]
            );
        };
        ensure!(
            format!("{err:#}").contains("hello expected"),
            "unexpected failure {err:#}"
        );
    }
    Ok(())
}

#[test]
fn comparison_checks_placeholders_absent_keys_and_whole_arrays() -> Result<()> {
    let mut bindings = Bindings::default();
    let got = json!({"epoch":"one","updates":[{"changes":[1],"seq":1}],"extra":null});
    let mut want = json!({"epoch":"@L1","updates":[{"changes":[1],"seq":1}]});
    bindings.compare(&want, &got, &[])?;
    assert!(bindings.compare(&want, &got, &["extra".into()]).is_err());
    want["epoch"] = json!("@L2");
    assert!(bindings.compare(&want, &got, &[]).is_err());
    want["epoch"] = json!("@L1");
    assert!(bindings
        .compare(
            &want,
            &json!({"epoch":"two","updates":want["updates"]}),
            &[]
        )
        .is_err());
    want["updates"][0]["changes"] = json!([2]);
    assert!(bindings.compare(&want, &got, &[]).is_err());
    let bad_hint = json!({"page":"p","attach":{"client":"c","mtime_ns":"@L1"}});
    assert!(kind(&bad_hint).is_err());
    Ok(())
}

#[tokio::test]
async fn a_deleted_refusal_cannot_disappear_on_redial() -> Result<()> {
    let mut book: Book = serde_json::from_slice(FIXTURE)?;
    let case = book
        .schedules
        .iter_mut()
        .find(|case| case.name == "raw-attach-missing-and-malformed-hash")
        .unwrap();
    let index = case
        .steps
        .iter()
        .position(|s| s["frame"]["type"] == "error")
        .unwrap();
    case.steps.remove(index);
    let err = replay(case).await.unwrap_err();
    ensure!(
        err.root_cause()
            .to_string()
            .contains("attach over open socket"),
        "unexpected failure {err:#}"
    );
    Ok(())
}

#[tokio::test]
async fn replay_rejects_a_changed_own_echo_and_an_extra_receipt() -> Result<()> {
    let mut book: Book = serde_json::from_slice(FIXTURE)?;
    let case = book
        .schedules
        .iter_mut()
        .find(|case| case.name == "load-naming-lineage-resumes")
        .unwrap();
    let echo = case
        .steps
        .iter()
        .position(|s| s["server"] == "p2" && s["frame"]["updates"][0]["clientID"] == "c2")
        .unwrap();
    let seq = &mut case.steps[echo]["frame"]["updates"][0]["seq"];
    let original = seq.take();
    *seq = json!(42);
    let err = replay(case).await.unwrap_err();
    ensure!(
        err.root_cause().to_string().contains("updates expected"),
        "unexpected failure {err:#}"
    );
    case.steps[echo]["frame"]["updates"][0]["seq"] = original;
    let state = case
        .steps
        .iter_mut()
        .find(|s| s["expect"]["server"].is_object())
        .unwrap();
    state["expect"]["server"]["receipts"] = json!({});
    let err = replay(case).await.unwrap_err();
    ensure!(
        err.root_cause()
            .to_string()
            .contains("server state expected"),
        "unexpected failure {err:#}"
    );
    Ok(())
}

/// An expectation of the server's state on a path with no session compares
/// what a load of the path yields and leaves no session behind: one left in
/// the registry would serve the next attach, which then makes no load.
#[tokio::test]
async fn an_expectation_on_an_unloaded_path_leaves_no_session() -> Result<()> {
    let book: Book = serde_json::from_slice(FIXTURE)?;
    let case = book
        .schedules
        .iter()
        .find(|case| case.name == "crash-after-acked-push-resumes")
        .context("fixture: the crash schedule")?;
    let detach = case
        .steps
        .iter()
        .position(|s| s.get("detach").is_some())
        .context("fixture: the detach")?;
    let expect = case
        .steps
        .iter()
        .find(|s| s["expect"]["server"]["path"] == "a.md")
        .context("fixture: an expectation of a.md")?;
    let mut run = Run::start(case).await?;
    let steps = case.steps[..=detach]
        .iter()
        .cloned()
        .chain([json!({"event": "reap", "path": "a.md"})]);
    for step in steps {
        tokio::time::timeout(WAIT, run.step(case, step)).await??;
    }
    ensure!(
        run.fx.registry.get("a.md").is_none(),
        "fixture: the reap leaves a.md with no session"
    );
    let mut wrong = expect.clone();
    wrong["expect"]["server"]["text"] = json!("a\n");
    let Err(err) = tokio::time::timeout(WAIT, run.step(case, wrong)).await? else {
        bail!("a wrong expectation on an unloaded path passed");
    };
    ensure!(
        format!("{err:#}").contains("server state expected"),
        "unexpected failure {err:#}"
    );
    ensure!(
        run.fx.registry.get("a.md").is_none(),
        "a failed expectation left a session"
    );
    tokio::time::timeout(WAIT, run.step(case, expect.clone())).await??;
    ensure!(
        run.fx.registry.get("a.md").is_none(),
        "an expectation left a session"
    );
    Ok(())
}

/// Every server frame of the fixture names only keys a frame of its type
/// has, and the same frame with another key is refused.
#[test]
fn a_server_frame_with_an_unknown_key_is_refused() -> Result<()> {
    let book: Book = serde_json::from_slice(FIXTURE)?;
    let mut types = BTreeSet::new();
    for step in book.schedules.iter().flat_map(|case| &case.steps) {
        if step.get("server").is_none() {
            continue;
        }
        let frame = &step["frame"];
        check_frame(frame)?;
        let mut extra = frame.clone();
        extra["extra"] = json!(1);
        let Err(err) = check_frame(&extra) else {
            bail!("a server frame with an unknown key passed: {extra}");
        };
        ensure!(
            err.to_string().contains("unknown field extra"),
            "unexpected failure {err:#}"
        );
        types.insert(string(frame, "type")?.to_owned());
    }
    ensure!(
        types.len() == 6,
        "fixture: a server frame of every type, got {types:?}"
    );
    Ok(())
}

/// A fault frame may omit keys every real frame of its type carries, as the
/// fault hellos `Book::validate` pins do, but a key no frame of its type
/// has, or a frame that is not an object, is refused where the fault step is
/// replayed.
#[tokio::test]
async fn a_fault_frame_with_an_unknown_key_is_refused() -> Result<()> {
    let mut book: Book = serde_json::from_slice(FIXTURE)?;
    for name in [
        "stop-hello-without-caps-then-older-snapshot",
        "stop-sync-route-404",
        "reset-row1-crlf-snapshot",
    ] {
        let case = book
            .schedules
            .iter()
            .find(|case| case.name == name)
            .context("fixture: a schedule with a pinned fault hello")?;
        replay(case).await.with_context(|| name.to_owned())?;
    }
    let case = book
        .schedules
        .iter_mut()
        .find(|case| case.name == "error-bad-seq-poisons")
        .context("fixture: a schedule with a fault error")?;
    let at = case
        .steps
        .iter()
        .position(|s| s.get("fault").is_some())
        .context("fixture: the fault step")?;
    for (frame, why) in [
        (
            json!({"type":"error","reason":"bad-seq","extra":1}),
            "unknown field extra",
        ),
        (json!(["error"]), "expected string in type"),
    ] {
        case.steps[at]["frame"] = frame;
        let Err(err) = replay(case).await else {
            bail!("a fault frame replayed: {}", case.steps[at]["frame"]);
        };
        ensure!(
            format!("{err:#}").contains(why),
            "unexpected failure {err:#}"
        );
    }
    Ok(())
}

/// An `evict-receipt` event evicts in memory alone, so a schedule records
/// the eviction with a push before any event that ends or copies the memory
/// state, and before it ends.
#[test]
fn an_eviction_not_recorded_by_a_push_is_refused() -> Result<()> {
    let mut book: Book = serde_json::from_slice(FIXTURE)?;
    book.validate()?;
    let find = |book: &Book, event: &str| {
        book.schedules
            .iter()
            .enumerate()
            .find_map(|(case, schedule)| {
                let at = schedule.steps.iter().position(|s| s["event"] == event)?;
                Some((case, at))
            })
    };
    let (case, at) = find(&book, "evict-receipt").context("fixture: an eviction")?;
    let (restarting, from) = find(&book, "restart").context("fixture: a restart")?;
    ensure!(
        restarting != case,
        "fixture: the restart is another schedule's"
    );
    // Moving the one restart keeps every count `validate` checks.
    let restart = book.schedules[restarting].steps.remove(from);
    book.schedules[case].steps.insert(at + 1, restart);
    let Err(err) = book.validate() else {
        bail!("an eviction followed by a restart validated");
    };
    ensure!(
        format!("{err:#}").contains("not recorded by a push"),
        "unexpected failure {err:#}"
    );
    let restart = book.schedules[case].steps.remove(at + 1);
    book.schedules[restarting].steps.insert(from, restart);
    book.validate()?;
    let evict = book.schedules[case].steps.remove(at);
    book.schedules[case].steps.push(evict);
    let Err(err) = book.validate() else {
        bail!("a schedule that ends in an eviction validated");
    };
    ensure!(
        format!("{err:#}").contains("not recorded by a push"),
        "unexpected failure {err:#}"
    );
    Ok(())
}

#[test]
fn the_schedule_reader_accepts_moved_with_its_six_keys() {
    let frame = serde_json::json!({"type":"moved","from":"a","to":"b","epoch":"L","intent_id":"m","done":true});
    check_frame(&frame).unwrap();
    for key in frame.as_object().unwrap().keys() {
        let mut missing = frame.clone();
        missing.as_object_mut().unwrap().remove(key);
        assert!(check_frame(&missing).is_err(), "{key}");
    }
    let mut extra = frame;
    extra["path"] = "a".into();
    assert!(check_frame(&extra).is_err());
}

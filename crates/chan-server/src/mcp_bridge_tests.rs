//! The bridge's wait for its tenant, and the hosted text a tenant's own
//! bridge serves, over the transport each platform binds: a Unix socket, or
//! a named pipe on Windows.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chan_llm::mcp::{HostedFuture, HostedPage, HostedText, HostedTextError, HostedWritten};
use chan_llm::HostedBase;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::watch;

use super::readiness::{self, FirstLook, Sessions};
use crate::control_socket::transport;
use crate::path_gate::host::McpServerFactory;

/// How long a test waits for a step it expects. A green run takes each step
/// long before this; a step that never comes ends the test red, not hung.
pub(super) const BOUND: Duration = Duration::from_secs(30);

/// How long a test waits to see a server send nothing where it must send
/// nothing. A server that should not answer yet and does answers well within
/// this; one that waits as it should sends nothing at all, so the wait never
/// ends a green run red.
const QUIET: Duration = Duration::from_millis(300);

/// A line-framed MCP client of a bridge or of a standalone server.
pub(super) struct Client {
    read: BufReader<Box<dyn AsyncRead + Send + Unpin>>,
    write: Box<dyn AsyncWrite + Send + Unpin>,
    next_id: u64,
}

impl Client {
    /// A client of the bridge bound at `socket`.
    pub(super) async fn connect(socket: &Path) -> Self {
        let client = transport::connect(socket)
            .await
            .expect("connect to the bridge");
        let (read, write) = client.into_split();
        Self::over(read, write)
    }

    fn over(
        read: impl AsyncRead + Send + Unpin + 'static,
        write: impl AsyncWrite + Send + Unpin + 'static,
    ) -> Self {
        Self {
            read: BufReader::new(Box::new(read)),
            write: Box::new(write),
            next_id: 1,
        }
    }

    pub(super) async fn send(&mut self, frame: &Value) {
        self.write
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .expect("write a frame");
    }

    /// The next frame the server sends, within the bound.
    pub(super) async fn reply(&mut self) -> Value {
        let mut line = String::new();
        let read = tokio::time::timeout(BOUND, self.read.read_line(&mut line))
            .await
            .expect("no frame came within the bound")
            .expect("read a frame");
        assert_ne!(read, 0, "the server closed the connection");
        serde_json::from_str(&line).expect("a JSON frame")
    }

    /// The replies to `ids`, by id, in whatever order they come.
    pub(super) async fn replies(&mut self, ids: &[u64]) -> BTreeMap<u64, Value> {
        let mut replies = BTreeMap::new();
        while replies.len() < ids.len() {
            let reply = self.reply().await;
            let id = reply["id"]
                .as_u64()
                .unwrap_or_else(|| panic!("a frame that answers no request: {reply}"));
            assert!(ids.contains(&id), "a reply to no request sent: {reply}");
            replies.insert(id, reply);
        }
        replies
    }

    /// The id the next request takes.
    pub(super) fn id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Send `initialize` and, once it is answered, `notifications/initialized`.
    pub(super) async fn initialize(&mut self) {
        let id = self.id();
        self.send(&initialize(id)).await;
        let reply = self.reply().await;
        assert_eq!(reply["result"]["serverInfo"]["name"], "chan", "{reply}");
        self.send(&initialized()).await;
    }

    /// How the server ended the connection, where it sent nothing first:
    /// the first read meets the end of the stream, or a reset, which a close
    /// over data the server left unread makes on a Unix socket.
    pub(super) async fn ending(&mut self) -> String {
        let mut line = String::new();
        match tokio::time::timeout(BOUND, self.read.read_line(&mut line)).await {
            Err(_) => "open".to_owned(),
            Ok(Ok(0)) => "ended".to_owned(),
            Ok(Ok(_)) => format!("answered {line}"),
            Ok(Err(error)) => failed_read(&error),
        }
    }

    /// How the server met the client within `bound`, nothing taken from the
    /// stream, so the replies are still there to read: `answered` where any
    /// byte came, `open` where nothing came, else how the connection ended
    /// with nothing sent, as [`Self::ending`] names it.
    pub(super) async fn met(&mut self, bound: Duration) -> String {
        match tokio::time::timeout(bound, self.read.fill_buf()).await {
            Err(_) => "open".to_owned(),
            Ok(Ok([])) => "ended".to_owned(),
            Ok(Ok(_)) => "answered".to_owned(),
            Ok(Err(error)) => failed_read(&error),
        }
    }

    /// What the tool `name` answers for `arguments` ([`answer`]).
    pub(super) async fn call(&mut self, name: &str, arguments: Value) -> Result<Value, Value> {
        let id = self.id();
        self.send(&tool_call(id, name, arguments)).await;
        let replies = self.replies(&[id]).await;
        answer(&replies[&id])
    }
}

/// What a client's read that failed tells of its connection: a reset or a
/// broken pipe ended it, which a close over data the server left unread
/// makes on a Unix socket; any other failure is named.
fn failed_read(error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe => "ended".to_owned(),
        _ => format!("failed {error}"),
    }
}

pub(super) fn initialize(id: u64) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "initialize",
        "params": {"protocolVersion": "2024-11-05", "capabilities": {},
            "clientInfo": {"name": "bridge-test", "version": "0"}}})
}

pub(super) fn initialized() -> Value {
    json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
}

pub(super) fn tool_call(id: u64, name: &str, arguments: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {"name": name, "arguments": arguments}})
}

/// A tool's answer: its JSON result, or the error the reply carries in its
/// place.
pub(super) fn answer(reply: &Value) -> Result<Value, Value> {
    if let Some(error) = reply.get("error") {
        return Err(error.clone());
    }
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("a reply with neither a result nor an error: {reply}"));
    if reply["result"]["isError"] == json!(true) {
        return Err(json!(text));
    }
    Ok(serde_json::from_str(text).unwrap_or_else(|_| json!(text)))
}

/// A workspace of its own holding `files`, opened, and the library that
/// registers it.
pub(super) struct Opened {
    pub(super) config: TempDir,
    pub(super) root: TempDir,
    pub(super) library: chan_workspace::Library,
    pub(super) workspace: Arc<chan_workspace::Workspace>,
}

pub(super) fn opened(files: &[(&str, &str)]) -> Opened {
    let config = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    for (rel, text) in files {
        std::fs::write(root.path().join(rel), text).unwrap();
    }
    let library = chan_workspace::Library::open_at(config.path().join("config.toml")).unwrap();
    library.register_workspace(root.path()).unwrap();
    let workspace = library.open_workspace(root.path()).unwrap();
    workspace.stop_open_recovery();
    Opened {
        config,
        root,
        library,
        workspace,
    }
}

pub(super) fn serve_config() -> chan_library::ServeConfig {
    chan_library::ServeConfig {
        addr: ([127, 0, 0, 1], 0).into(),
        prefix: "/workspace".into(),
        no_token: true,
        idle_timeout: None,
        open_browser: false,
        search_aggression: None,
        verbose: false,
        settings_disabled: false,
    }
}

/// A workspace tenant built as a host builds one, its bridge bound.
pub(super) struct Tenant {
    pub(super) artifacts: crate::AppArtifacts,
    tasks_stopped: bool,
    pub(super) root: TempDir,
    _config: TempDir,
}

impl Tenant {
    /// A tenant over a fresh workspace holding `files`.
    pub(super) async fn build(files: &[(&str, &str)]) -> Self {
        let opened = opened(files);
        let artifacts = crate::build_app(
            opened.library,
            opened.workspace,
            &serve_config(),
            Default::default(),
            chan_library::UnserveMode::Unsupported,
            None,
        )
        .await
        .unwrap();
        Self {
            artifacts,
            tasks_stopped: false,
            root: opened.root,
            _config: opened.config,
        }
    }

    pub(super) fn state(&self) -> &Arc<crate::state::AppState> {
        &self.artifacts.state
    }

    pub(super) fn socket(&self) -> PathBuf {
        self.artifacts
            .mcp_bridge
            .as_ref()
            .expect("the tenant bound its bridge")
            .socket_path()
            .to_path_buf()
    }

    pub(super) fn workspace(&self) -> Arc<chan_workspace::Workspace> {
        self.state().workspace.test_workspace().unwrap()
    }

    /// Stop the tenant's background tasks, its flushers among them, so text
    /// a test applies to a session stays unwritten.
    pub(super) async fn stop_tasks(&mut self) {
        self.artifacts.tasks.shutdown().await;
        self.tasks_stopped = true;
    }

    /// Let the tenant go: its tasks, its bridge and its workspace.
    pub(super) async fn end(mut self) {
        if !self.tasks_stopped {
            self.artifacts.tasks.shutdown().await;
        }
        drop(self.artifacts.mcp_bridge.take());
        if let Some(cell) = self.artifacts.state.workspace_cell.write().await.take() {
            cell.indexer.cancel();
            cell.workspace.stop_open_recovery();
        }
    }
}

/// What a bridge's sessions called, counted: its hosted text adapter's reads
/// and its workspace resolver's calls.
#[derive(Default)]
struct Probes {
    reads: AtomicUsize,
    resolves: AtomicUsize,
}

impl Probes {
    fn counts(&self) -> (usize, usize) {
        (
            self.reads.load(Ordering::SeqCst),
            self.resolves.load(Ordering::SeqCst),
        )
    }
}

/// A resolver that counts its calls and finds no workspace, so a tool
/// answers that the workspace is closed.
fn probe_resolver(
    probes: &Arc<Probes>,
) -> impl Fn() -> std::future::Ready<Option<Arc<chan_workspace::Workspace>>> + Send + Sync + 'static
{
    let probes = Arc::clone(probes);
    move || {
        probes.resolves.fetch_add(1, Ordering::SeqCst);
        std::future::ready(None)
    }
}

/// A hosted text adapter that counts its reads, each served one fixed page.
struct ProbeText(Arc<Probes>);

impl HostedText for ProbeText {
    fn read(
        &self,
        _path: String,
        _offset: u64,
        _expected_base: Option<HostedBase>,
        _cancel: Arc<AtomicBool>,
    ) -> HostedFuture<'_, HostedPage> {
        Box::pin(async move {
            self.0.reads.fetch_add(1, Ordering::SeqCst);
            Ok(HostedPage {
                content: "probe\n".to_owned(),
                size: 6,
                mtime_ns: None,
                base: None,
            })
        })
    }

    fn write(
        &self,
        _path: String,
        _content: String,
        _expected_base: Option<HostedBase>,
        _expected_mtime_ns: Option<i64>,
        _cancel: Arc<AtomicBool>,
    ) -> HostedFuture<'_, HostedWritten> {
        Box::pin(async { Err(HostedTextError::Busy) })
    }
}

/// What a tenant sends once it is ready: a factory whose servers answer
/// `read_file` by a [`ProbeText`] and resolve the workspace through a
/// [`probe_resolver`], both counted in `probes`.
fn probe_factory(probes: &Arc<Probes>) -> Option<McpServerFactory> {
    Some(McpServerFactory::test_over(
        probe_resolver(probes),
        Arc::new(ProbeText(Arc::clone(probes))),
    ))
}

/// A sender that sent a factory of `probes`, and a receiver subscribed
/// after it sent: the factory is that receiver's current value and no
/// change to it or to a clone of it, so only a look at the current value
/// finds it.
fn sent_before_subscribing(
    probes: &Arc<Probes>,
) -> (
    watch::Sender<Option<McpServerFactory>>,
    watch::Receiver<Option<McpServerFactory>>,
) {
    let sender = watch::Sender::new(None);
    sender.send_replace(probe_factory(probes));
    let ready = sender.subscribe();
    (sender, ready)
}

/// A client of the bridge at `socket` that sends, at once, `initialize`,
/// `notifications/initialized`, `read_file` and `list_files`, and the
/// bridge's sessions once `waiting` of them wait for the tenant. A Windows
/// pipe instance is renewed at the accept that makes its session, so a
/// client connects only once the one before it has a session.
async fn waiting_client(
    socket: &Path,
    sessions: &mut watch::Receiver<Sessions>,
    waiting: usize,
) -> Client {
    let mut client = Client::connect(socket).await;
    send_requests(&mut client).await;
    let found = tokio::time::timeout(BOUND, sessions.wait_for(|now| now.waiting == waiting))
        .await
        .map(|now| now.map(|now| now.waiting).ok());
    assert_eq!(
        found,
        Ok(Some(waiting)),
        "the bridge's sessions waiting for the tenant, against those connected"
    );
    client
}

async fn send_requests(client: &mut Client) {
    client.send(&initialize(1)).await;
    client.send(&initialized()).await;
    client
        .send(&tool_call(2, "read_file", json!({"path": "a.md"})))
        .await;
    client.send(&tool_call(3, "list_files", json!({}))).await;
}

/// The answers to [`send_requests`]: the server's name, the page
/// `read_file` served, and what `list_files` answered.
type Answers = (Value, Result<Value, Value>, Result<Value, Value>);

/// What a client that sent [`send_requests`] was answered.
async fn answered(client: &mut Client) -> Answers {
    let replies = client.replies(&[1, 2, 3]).await;
    let page = answer(&replies[&2]).map(|page| page["content"].clone());
    let listed = answer(&replies[&3]).map_err(|error| error["message"].clone());
    (
        replies[&1]["result"]["serverInfo"]["name"].clone(),
        page,
        listed,
    )
}

/// What a client that sent [`send_requests`] was answered, or, where the
/// server sent nothing, how it met the client ([`Client::met`]): a session
/// that ends unserved fails the caller's assertion, not a read here.
async fn answered_or_not(client: &mut Client) -> Result<Answers, String> {
    match client.met(BOUND).await.as_str() {
        "answered" => Ok(answered(client).await),
        met => Err(met.to_owned()),
    }
}

/// What a session a [`probe_factory`] serves answers [`send_requests`]: the
/// server's name, the probe's page, and the closed workspace its resolver
/// finds.
fn probe_answers() -> Answers {
    (
        json!("chan"),
        Ok(json!("probe\n")),
        Err(json!("workspace is closed")),
    )
}

fn first_looks(sessions: &watch::Receiver<Sessions>) -> Vec<FirstLook> {
    sessions.borrow().first_looks.clone()
}

/// What a client met and what its bridge did by then: what the client was
/// answered, or how its connection ended unanswered ([`answered_or_not`]);
/// the adapter's reads and the resolver's calls; and the first look of each
/// of the bridge's sessions.
type Met = (Result<Answers, String>, (usize, usize), Vec<FirstLook>);

/// What a client that connects to `bridge` now and sends [`send_requests`]
/// meets, the calls counted in `probes`.
async fn connected_now(bridge: &super::BridgeHandle, probes: &Probes) -> Met {
    let sessions = readiness::sessions(bridge.socket_path());
    let mut client = Client::connect(bridge.socket_path()).await;
    send_requests(&mut client).await;
    let answered = answered_or_not(&mut client).await;
    (answered, probes.counts(), first_looks(&sessions))
}

/// What the one client of a bridge meets where its session found a
/// [`probe_factory`] at its first look and served it.
fn served_at_first_look() -> Met {
    (Ok(probe_answers()), (1, 1), vec![FirstLook::Immediate])
}

/// A bridge serves no session before its tenant is ready, and never waits
/// for it in its accept loop: two clients that send their requests at once
/// both have a session, each waiting for the tenant with nothing read, and
/// a tenant whose readiness drops unsent ends both, nothing answered: with
/// no factory sent there is neither an adapter nor a resolver to call. Once
/// the factory is sent, every request of both clients is answered,
/// `read_file` by the factory's adapter and `list_files` through its
/// resolver; a client that connects after the sender is gone is served at
/// once, as is one of a bridge whose tenant was ready before it bound.
#[tokio::test]
async fn bridge_serves_no_session_until_ready() {
    tokio::time::timeout(4 * BOUND, async {
        let served = probe_answers();

        let (sender, ready) = watch::channel(None);
        let bridge = super::start(super::pick_socket_path(), ready).unwrap();
        let mut sessions = readiness::sessions(bridge.socket_path());
        let mut first = waiting_client(bridge.socket_path(), &mut sessions, 1).await;
        let mut second = waiting_client(bridge.socket_path(), &mut sessions, 2).await;
        drop(sender);
        let ended = [first.ending().await, second.ending().await];
        assert_eq!(
            (ended, first_looks(&sessions)),
            (
                ["ended".to_owned(), "ended".to_owned()],
                vec![FirstLook::Waited, FirstLook::Waited]
            ),
            "readiness dropped unsent: (how each client's connection ended, each session's \
             first look)"
        );
        drop(bridge);

        let probes = Arc::new(Probes::default());
        let (sender, ready) = watch::channel(None);
        let bridge = super::start(super::pick_socket_path(), ready).unwrap();
        let mut sessions = readiness::sessions(bridge.socket_path());
        let mut first = waiting_client(bridge.socket_path(), &mut sessions, 1).await;
        let mut second = waiting_client(bridge.socket_path(), &mut sessions, 2).await;
        sender.send_replace(probe_factory(&probes));
        let both = [answered(&mut first).await, answered(&mut second).await];
        let counted = probes.counts();
        drop(sender);
        let mut third = Client::connect(bridge.socket_path()).await;
        send_requests(&mut third).await;
        let late = answered(&mut third).await;
        assert_eq!(
            (both, counted, late, probes.counts(), first_looks(&sessions)),
            (
                [served.clone(), served.clone()],
                (2, 2),
                served.clone(),
                (3, 3),
                vec![FirstLook::Waited, FirstLook::Waited, FirstLook::Immediate]
            ),
            "readiness sent: (what the two waiting clients were answered, the adapter's \
             reads and the resolver's calls then, what a client connected after the sender \
             dropped was answered, the counts after it, each session's first look)"
        );
        drop(bridge);

        let probes = Arc::new(Probes::default());
        let ready = watch::channel(probe_factory(&probes)).1;
        let bridge = super::start(super::pick_socket_path(), ready).unwrap();
        let sessions = readiness::sessions(bridge.socket_path());
        let mut client = Client::connect(bridge.socket_path()).await;
        send_requests(&mut client).await;
        assert_eq!(
            (
                answered_or_not(&mut client).await,
                probes.counts(),
                first_looks(&sessions)
            ),
            (Ok(served), (1, 1), vec![FirstLook::Immediate]),
            "ready before the bridge bound, its sender gone: (what a client was answered, or \
             how its connection ended unanswered, the adapter's reads and the resolver's calls, \
             the session's first look)"
        );
    })
    .await
    .expect("the test body did not end within its bound");
}

/// A factory sent before a session connects serves that session at its
/// first look, its sender still there: where the bridge's receiver
/// subscribed after the send, so that the session meets the factory as its
/// current value and never as a change, and where the bridge was bound
/// before the send.
#[tokio::test]
async fn bridge_serves_a_factory_sent_before_the_session_connects() {
    tokio::time::timeout(4 * BOUND, async {
        let probes = Arc::new(Probes::default());
        let (sender, ready) = sent_before_subscribing(&probes);
        let bridge = super::start(super::pick_socket_path(), ready).unwrap();
        let subscribed_after = connected_now(&bridge, &probes).await;
        drop((bridge, sender));

        let probes = Arc::new(Probes::default());
        let (sender, ready) = watch::channel(None);
        let bridge = super::start(super::pick_socket_path(), ready).unwrap();
        sender.send_replace(probe_factory(&probes));
        let bound_before = connected_now(&bridge, &probes).await;
        drop((bridge, sender));

        assert_eq!(
            (subscribed_after, bound_before),
            (served_at_first_look(), served_at_first_look()),
            "a factory sent before the session connected, its sender kept: what the client \
             met of a bridge whose receiver subscribed after the send, then of one bound \
             before it"
        );
    })
    .await
    .expect("the test body did not end within its bound");
}

/// A factory sent while a session waits for it serves that session: its
/// first look found none, nothing answers its client while it waits, and
/// every request the client had sent by then is answered once the factory
/// comes.
#[tokio::test]
async fn bridge_serves_a_factory_sent_while_the_session_waits() {
    tokio::time::timeout(4 * BOUND, async {
        let probes = Arc::new(Probes::default());
        let (sender, ready) = watch::channel(None);
        let bridge = super::start(super::pick_socket_path(), ready).unwrap();
        let mut sessions = readiness::sessions(bridge.socket_path());
        let mut client = waiting_client(bridge.socket_path(), &mut sessions, 1).await;
        let while_waiting = client.met(QUIET).await;
        sender.send_replace(probe_factory(&probes));
        let answered = answered_or_not(&mut client).await;
        assert_eq!(
            (
                while_waiting,
                answered,
                probes.counts(),
                first_looks(&sessions)
            ),
            (
                "open".to_owned(),
                Ok(probe_answers()),
                (1, 1),
                vec![FirstLook::Waited]
            ),
            "a factory sent while the session waited: (how the server met the client \
             before the send, what the client was answered after it, the adapter's reads \
             and the resolver's calls, the session's first look)"
        );
        drop((bridge, sender));
    })
    .await
    .expect("the test body did not end within its bound");
}

/// A sender dropped while `ready` holds no factory ends its sessions with
/// nothing answered: the session that waited when it dropped, whose client
/// had sent its requests, and the session of a client that connects after
/// it, which finds no factory at its first look and none to wait for.
#[tokio::test]
async fn bridge_ends_a_session_whose_sender_dropped_unsent() {
    tokio::time::timeout(4 * BOUND, async {
        let (sender, ready) = watch::channel(None);
        let bridge = super::start(super::pick_socket_path(), ready).unwrap();
        let mut sessions = readiness::sessions(bridge.socket_path());
        let mut waited = waiting_client(bridge.socket_path(), &mut sessions, 1).await;
        drop(sender);
        let waited = waited.ending().await;
        let mut late = Client::connect(bridge.socket_path()).await;
        let late = late.ending().await;
        assert_eq!(
            (waited, late, first_looks(&sessions)),
            (
                "ended".to_owned(),
                "ended".to_owned(),
                vec![FirstLook::Waited, FirstLook::Waited]
            ),
            "a sender dropped with nothing sent: (how the connection of the client that \
             waited ended, how that of a client connected after the drop ended, each \
             session's first look)"
        );
        drop(bridge);
    })
    .await
    .expect("the test body did not end within its bound");
}

/// A factory whose sender dropped after it sent still serves a session
/// that connects after the drop, at its first look: where the bridge's
/// receiver subscribed after the send, so that the session meets the
/// factory as its current value and never as a change, and where the
/// bridge was bound before the send.
#[tokio::test]
async fn bridge_serves_a_factory_whose_sender_dropped_after_it_sent() {
    tokio::time::timeout(4 * BOUND, async {
        let probes = Arc::new(Probes::default());
        let (sender, ready) = sent_before_subscribing(&probes);
        drop(sender);
        let bridge = super::start(super::pick_socket_path(), ready).unwrap();
        let subscribed_after = connected_now(&bridge, &probes).await;
        drop(bridge);

        let probes = Arc::new(Probes::default());
        let (sender, ready) = watch::channel(None);
        let bridge = super::start(super::pick_socket_path(), ready).unwrap();
        sender.send_replace(probe_factory(&probes));
        drop(sender);
        let bound_before = connected_now(&bridge, &probes).await;
        drop(bridge);

        assert_eq!(
            (subscribed_after, bound_before),
            (served_at_first_look(), served_at_first_look()),
            "a factory whose sender dropped after it sent: what a client connected after \
             the drop met of a bridge whose receiver subscribed after the send, then of \
             one bound before it"
        );
    })
    .await
    .expect("the test body did not end within its bound");
}

/// A tenant's bridge is bound before the tenant loads the recovery records
/// a previous process left, and serves nothing until they are loaded: a
/// client that connects while the load is held has a session that found no
/// factory at its first look, its `initialize` is not answered while the
/// load is held, and once the load ends the same client is answered.
#[tokio::test]
async fn tenant_bridge_waits_for_the_recovery_load() {
    tokio::time::timeout(4 * BOUND, async {
        let Opened {
            config,
            root,
            library,
            workspace,
        } = opened(&[("a.md", "text\n")]);
        let (at_hold, release) = readiness::hold_recovery_load(root.path());
        let building = tokio::spawn(async move {
            crate::build_app(
                library,
                workspace,
                &serve_config(),
                Default::default(),
                chan_library::UnserveMode::Unsupported,
                None,
            )
            .await
        });
        let socket = tokio::time::timeout(BOUND, at_hold)
            .await
            .expect("the tenant's recovery load was not reached")
            .expect("the hold was dropped unrun")
            .expect("the tenant advertised no bridge endpoint");
        let mut sessions = readiness::sessions(&socket);
        let mut client = Client::connect(&socket).await;
        let id = client.id();
        client.send(&initialize(id)).await;
        let looked =
            tokio::time::timeout(BOUND, sessions.wait_for(|now| !now.first_looks.is_empty()))
                .await
                .map(|now| now.map(|now| now.first_looks.clone()).ok());
        let met = client.met(QUIET).await;
        assert_eq!(
            (looked, met),
            (Ok(Some(vec![FirstLook::Waited])), "open".to_owned()),
            "while the recovery load is held: (the first look of the session accepted, how \
             the server met the client's `initialize`)"
        );
        release.send(()).unwrap();
        let artifacts = building.await.unwrap().unwrap();
        let tenant = Tenant {
            artifacts,
            tasks_stopped: false,
            root,
            _config: config,
        };
        let reply = client.reply().await;
        assert_eq!(reply["result"]["serverInfo"]["name"], "chan", "{reply}");
        client.send(&initialized()).await;
        let listed = client.call("list_files", json!({})).await;
        assert!(
            listed
                .as_ref()
                .is_ok_and(|listed| listed.to_string().contains("a.md")),
            "list_files once the load ended: {listed:?}"
        );
        tenant.end().await;
    })
    .await
    .expect("the test body did not end within its bound");
}

/// A standalone tenant's start loads the recovery records a previous
/// process left from the workspace it opened, whoever holds its cell: with
/// the cell held for writing from just before its recovery load, a record
/// still becomes a session before the bridge serves.
/// A close cannot hold the tenant's editors through the cell until the
/// records are loaded: no handle is installed at the start's hold or in the
/// load, and one is once the tenant is built.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tenant_start_loads_recoveries_beside_a_held_cell_before_a_close_can_hold_editors() {
    tokio::time::timeout(4 * BOUND, async {
        let Opened {
            config,
            root,
            library,
            workspace,
        } = opened(&[("a.md", "hello")]);
        crate::path_gate::doc_sessions::leave_dirty_record_in(
            &workspace,
            "a.md",
            json!([5, [0, "Y"]]),
        )
        .await;
        let (at_start, start_release) = readiness::hold_recovery_start(root.path());
        let (mut at_load, load_release) = readiness::hold_recovery_load(root.path());
        let mut building = tokio::spawn(async move {
            crate::build_app(
                library,
                workspace,
                &serve_config(),
                Default::default(),
                chan_library::UnserveMode::Standalone,
                None,
            )
            .await
        });
        let state = tokio::time::timeout(BOUND, at_start)
            .await
            .expect("the tenant's start did not reach its recovery load")
            .expect("the hold was dropped unrun");
        let chan_library::UnserveScope::Standalone { editors, .. } = state.workspace.test_scope()
        else {
            panic!("a standalone tenant's close scope");
        };
        let editors = Arc::clone(editors);
        let held = Arc::clone(&state.workspace_cell).write_owned().await;
        let none_at_start = editors.cell().is_none();
        start_release.send(()).unwrap();
        let mut built = None;
        let loading = tokio::select! {
            at = &mut at_load => at.ok(),
            done = &mut building => {
                built = Some(done);
                None
            }
        };
        let none_in_load = loading.as_ref().map(|_| editors.cell().is_none());
        let mut served = None;
        if let Some(endpoint) = loading {
            let socket = endpoint.expect("the tenant advertised no bridge endpoint");
            let mut client = Client::connect(&socket).await;
            let id = client.id();
            client.send(&initialize(id)).await;
            load_release.send(()).unwrap();
            let reply = client.reply().await;
            assert_eq!(reply["result"]["serverInfo"]["name"], "chan", "{reply}");
            served = Some(
                state
                    .workspace
                    .test_docs()
                    .get("a.md")
                    .map(|session| session.http_read_view().content),
            );
        }
        let artifacts = match built {
            Some(done) => done,
            None => building.await,
        }
        .unwrap()
        .unwrap();
        let installed = editors.cell().is_some();
        drop(held);
        drop(state);
        Tenant {
            artifacts,
            tasks_stopped: false,
            root,
            _config: config,
        }
        .end()
        .await;
        assert_eq!(
            (none_at_start, none_in_load, served, installed),
            (true, Some(true), Some(Some("helloY".to_owned())), true),
            "a start beside a cell held for writing: (no editors' handle at the start's hold, \
             none in the recovery load or the load not reached, the recovered session's text \
             once the bridge first answered, a handle once the tenant is built)"
        );
    })
    .await
    .expect("the test body did not end within its bound");
}

/// The page a tenant's own bridge serves of a live document is its session's
/// head, never the disk: text applied over the file and not written answers
/// with its base at the head's version.
#[tokio::test]
async fn hosted_bridge_reads_the_live_head() {
    tokio::time::timeout(4 * BOUND, async {
        let mut tenant = Tenant::build(&[("a.md", "disk\n")]).await;
        tenant.stop_tasks().await;
        let workspace = tenant.workspace();
        let doc = tenant
            .state()
            .workspace
            .test_docs()
            .attach(&workspace, "a.md", "window", None)
            .await
            .unwrap();
        doc.session().apply_replace("writer", "live\n").unwrap();
        drop(workspace);
        let head = doc.session().http_read_view();
        let mut client = Client::connect(&tenant.socket()).await;
        client.initialize().await;
        let page = client
            .call("read_file", json!({"path": "a.md"}))
            .await
            .expect("the live head is served");
        assert_eq!(
            (
                &page["content"],
                &page["size"],
                page.get("mtime_ns"),
                &page["base"]["path"],
                &page["base"]["epoch"],
                &page["base"]["version"],
                std::fs::read_to_string(tenant.root.path().join("a.md")).unwrap(),
            ),
            (
                &json!("live\n"),
                &json!(5),
                None,
                &json!("a.md"),
                &json!(head.epoch),
                &json!(head.authority_version),
                "disk\n".to_owned(),
            ),
            "the page: (its text, its size, its time, its base's path, epoch and version, \
             the file): {page}"
        );
        drop(doc);
        tenant.end().await;
    })
    .await
    .expect("the test body did not end within its bound");
}

/// A standalone server over a workspace of its own, which holds whatever
/// bytes a test puts in it.
struct Standalone {
    client: Client,
    opened: Opened,
    _serving: tokio::task::JoinHandle<()>,
}

impl Standalone {
    async fn start() -> Self {
        let opened = opened(&[]);
        let server = chan_llm::mcp::Server::new(Arc::clone(&opened.workspace));
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let (read, write) = tokio::io::split(theirs);
        let serving = tokio::spawn(async move {
            let _ = server.serve_io(read, write).await;
        });
        let (read, write) = tokio::io::split(ours);
        let mut client = Client::over(read, write);
        client.initialize().await;
        Self {
            client,
            opened,
            _serving: serving,
        }
    }

    fn put(&self, rel: &str, text: &str) {
        std::fs::write(self.opened.root.path().join(rel), text).unwrap();
    }
}

/// One byte into the first two-byte character of `text`.
fn inside_a_character(text: &str) -> u64 {
    let (at, _) = text
        .char_indices()
        .find(|(_, ch)| ch.len_utf8() == 2)
        .unwrap_or_else(|| panic!("fixture: no two-byte character in {text:?}"));
    at as u64 + 1
}

/// A drawing's file whose one text element holds a two-byte character.
fn drawing_with_text() -> String {
    json!({
        "type": "excalidraw",
        "version": 2,
        "source": "t",
        "elements": [{
            "id": "t1",
            "type": "text",
            "text": "\u{e9}t\u{e9}",
            "version": 1,
            "versionNonce": 1,
            "index": "a1",
            "isDeleted": false,
        }],
        "appState": {},
        "files": {},
    })
    .to_string()
}

/// An offset one byte into a two-byte character answers, on each surface a
/// tenant's bridge serves (a live document's head, a dormant file with its
/// stored history, a cold file, a live drawing's scene), exactly what a
/// standalone server answers at that offset of the same bytes: the bytes
/// the bridge served at offset 0.
#[tokio::test]
async fn hosted_inside_character_offsets_answer_as_standalone() {
    tokio::time::timeout(4 * BOUND, async {
        let drawing = drawing_with_text();
        let mut tenant = Tenant::build(&[
            ("live.md", "\u{e9} disk\n"),
            ("dormant.md", "\u{fc} dormant\n"),
            ("cold.md", "\u{f6} cold\n"),
            ("d.excalidraw", &drawing),
        ])
        .await;
        tenant.stop_tasks().await;
        let workspace = tenant.workspace();
        let stat = workspace.stat("dormant.md").unwrap();
        crate::path_gate::doc_sessions::seed_cold_checkpoint(
            &workspace,
            "dormant.md",
            "\u{fc} dormant\n".as_bytes(),
            stat.mtime_ns,
            7,
        );
        let doc = tenant
            .state()
            .workspace
            .test_docs()
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        doc.session()
            .apply_replace("writer", "\u{e9} live\n")
            .unwrap();
        let canvas = tenant
            .state()
            .workspace
            .test_scenes()
            .attach(&workspace, "d.excalidraw", "window")
            .await
            .unwrap();
        drop(workspace);
        let mut client = Client::connect(&tenant.socket()).await;
        client.initialize().await;
        let mut standalone = Standalone::start().await;
        let mut seen = Vec::new();
        let mut owed = Vec::new();
        for rel in ["live.md", "dormant.md", "cold.md", "d.excalidraw"] {
            let served = client
                .call("read_file", json!({"path": rel}))
                .await
                .unwrap_or_else(|error| panic!("{rel} was not served from offset 0: {error}"));
            let text = served["content"].as_str().unwrap().to_owned();
            assert_eq!(
                served["size"],
                json!(text.len()),
                "fixture: {rel}'s first page is the whole text"
            );
            let offset = inside_a_character(&text);
            standalone.put(rel, &text);
            let arguments = json!({"path": rel, "offset": offset});
            seen.push((rel, client.call("read_file", arguments.clone()).await));
            owed.push((rel, standalone.client.call("read_file", arguments).await));
        }
        assert!(
            owed.iter().all(|(_, owed)| owed.is_err()),
            "fixture: the standalone server refuses each offset inside a character: {owed:?}"
        );
        assert_eq!(
            seen, owed,
            "each surface: the bridge's answer one byte into a character, against the \
             standalone server's for the same bytes"
        );
        drop((doc, canvas));
        tenant.end().await;
    })
    .await
    .expect("the test body did not end within its bound");
}

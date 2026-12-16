//! A document edit the server acknowledged survives the server's crash.
//!
//! Each test runs real `chan serve` processes over one sandboxed home and one
//! workspace root, plays a page over the document socket (`/api/doc/ws`)
//! with a WebSocket client, crashes the server with `Child::kill` (SIGKILL on
//! Unix, `TerminateProcess` on Windows), starts a new `chan serve` over the
//! same home and root, and reads what a fresh attach serves. A `push-ok` is
//! the server's word that the edit is kept, so the restarted server serves
//! every acknowledged edit, in order, and nothing else.
//!
//! Every server runs in the sandbox `devserver_resilience.rs` uses: a cleared
//! environment rebuilt with the `CHAN_*` namespace removed, its own temporary
//! `CHAN_HOME`, `HOME`, runtime directory and `TMPDIR`, the desktop and
//! devserver handoffs off, `--port 0` and no browser. Every server is owned
//! by a [`Server`], whose `Drop` kills and reaps it, so a failing assertion
//! never strands one. On Windows the library is isolated by `CHAN_HOME`
//! alone, since a Windows profile is not found through `HOME`.
//!
//! The tests keep the default run short: a few kills each. Another run
//! sets `CHAN_TEST_DURABLE_ACK_ROUNDS` to the number of kills each test makes.
//! This process reads it, and no server sees it, since a child's `CHAN_*`
//! namespace is removed. Every round runs to its end and a test fails once,
//! at its end, naming every round that lost or changed text, so a long run
//! reports how many of its rounds were red.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::Message;

// The library compiles its test harness for its own tests alone, so the
// file of it that scrubs a child's environment is mounted here by path.
#[path = "../src/test_env/child_env.rs"]
mod child_env;

mod support;

use support::{Server, Transcript};

/// The built `chan` binary under test (Cargo points this at the target dir).
const CHAN: &str = env!("CARGO_BIN_EXE_chan");

/// The number of kills each test makes, read by this process alone.
const ROUNDS_VAR: &str = "CHAN_TEST_DURABLE_ACK_ROUNDS";

/// The document every test edits, and its text before the first edit. The
/// edits go after its last line, so an outside write to its first line
/// merges cleanly with them.
const DOC: &str = "note.md";
const FIRST_TEXT: &str = "alpha\nbeta\ngamma\ndelta\n";

/// The page's collab identity on every push.
const CLIENT_ID: &str = "durable-ack-page";

/// The start of the line that carries the ready URL on a serve's stderr.
const READY_URL: &str = "http://127.0.0.1:";

/// The words of the line a server logs when a load merged an outside edit
/// into a recovered document.
const MERGE_LOG: &str = "merged an outside edit";

/// How long a serve may take to print its ready URL, a frame to arrive, and
/// a killed server to be reaped. Generous for a loaded build box.
const READY_BOUND: Duration = Duration::from_secs(60);
const FRAME_BOUND: Duration = Duration::from_secs(30);
const REAP_BOUND: Duration = Duration::from_secs(10);

/// The flush debounce is 800 ms after the last edit, taken at the flusher's
/// next 200 ms tick, so a flush lands between about 800 and 1000 ms. Kills
/// spread from before it to well after it.
const FLUSH_WINDOW_START: Duration = Duration::from_millis(700);
const FLUSH_WINDOW_END: Duration = Duration::from_millis(1600);
const FLUSH_WINDOW_KILLS: usize = 12;

/// A large push is about 100 KiB: this many lines of this many bytes. Four
/// of them carry the journal past its 256 KiB bound by the third.
const LARGE_LINES: usize = 100;
const LARGE_LINE_BYTES: usize = 1024;
const LARGE_PUSHES: usize = 4;

/// The kills after the last large push spread over this span.
const REWRITE_WINDOW: Duration = Duration::from_millis(400);

// ---------------------------------------------------------------------------
// Sandbox and server plumbing.
// ---------------------------------------------------------------------------

/// Per-test sandbox: a redirected `CHAN_HOME`, `HOME` and runtime directory,
/// plus a scratch area for the workspace root. Dropping it removes all of
/// them.
struct Sandbox {
    chan_home: TempDir,
    home: TempDir,
    runtime: TempDir,
    scratch: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let runtime = tempfile::tempdir().expect("runtime tempdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700))
                .expect("private runtime dir");
        }
        Self {
            chan_home: tempfile::tempdir().expect("chan home tempdir"),
            home: tempfile::tempdir().expect("home tempdir"),
            runtime,
            scratch: tempfile::tempdir().expect("scratch tempdir"),
        }
    }

    /// A fresh, empty workspace root under the scratch area.
    fn workspace(&self, name: &str) -> PathBuf {
        let root = self.scratch.path().join(name);
        std::fs::create_dir_all(&root).expect("create workspace root");
        root
    }

    /// A `chan` command with ambient chan settings removed before applying
    /// the sandbox environment, including its isolated homes and handoff
    /// policy. The log filter is set so a document load's merge line, an
    /// info line, reaches stderr whatever the caller's `RUST_LOG` says.
    fn command(&self) -> Command {
        let mut cmd = Command::new(CHAN);
        cmd.env_clear()
            .envs(child_env::scrubbed_process_env())
            .env("CHAN_HOME", self.chan_home.path())
            .env("HOME", self.home.path())
            .env("XDG_RUNTIME_DIR", self.runtime.path())
            .env("TMPDIR", self.runtime.path())
            .env("CHAN_NO_DESKTOP_HANDOFF", "1")
            .env("CHAN_NO_DEVSERVER_HANDOFF", "1")
            .env("RUST_LOG", "warn,chan_server::doc_sessions=info")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }
}

/// Where a serve answers: its address, the prefix its routes sit under, and
/// the token its ready URL carries.
struct Endpoint {
    authority: String,
    prefix: String,
    token: Option<String>,
}

impl Endpoint {
    /// Read the endpoint from the line that carries the ready URL,
    /// `http://<addr><prefix>/[index.html][?t=<token>]`.
    fn parse(line: &str) -> Self {
        let start = line.find("http://").expect("http:// in the ready line");
        let url = line[start + "http://".len()..]
            .split_whitespace()
            .next()
            .expect("a URL after http://");
        let (location, query) = url.split_once('?').unwrap_or((url, ""));
        let (authority, path) = location.split_once('/').unwrap_or((location, ""));
        let path = path.trim_end_matches("index.html").trim_end_matches('/');
        Self {
            authority: authority.to_string(),
            prefix: if path.is_empty() {
                String::new()
            } else {
                format!("/{path}")
            },
            token: query
                .split('&')
                .find_map(|pair| pair.strip_prefix("t="))
                .map(str::to_string),
        }
    }

    fn doc_url(&self) -> String {
        let token = self
            .token
            .as_deref()
            .map(|token| format!("&t={token}"))
            .unwrap_or_default();
        format!(
            "ws://{}{}/api/doc/ws?path={DOC}&w=durable-ack{token}",
            self.authority, self.prefix
        )
    }
}

/// A running serve and the name its failures are reported under.
struct Live {
    server: Server,
    endpoint: Endpoint,
    /// The round whose restart started it; `None` for the first server.
    round: Option<usize>,
}

impl Live {
    /// Start `chan serve <root>` standalone on an OS-assigned port and
    /// return it once its ready URL is printed.
    async fn spawn(sandbox: &Sandbox, root: &Path, round: Option<usize>) -> Self {
        let mut cmd = sandbox.command();
        cmd.arg("serve")
            .arg(root)
            // `--here` serves the path verbatim, sidestepping the
            // enclosing-VCS refusal in case the temp dir lands inside a
            // working tree.
            .arg("--here")
            .arg("--standalone")
            .args(["--port", "0", "--no-browser"]);
        let mut child = cmd.spawn().expect("spawn chan serve");
        let out = Transcript::capture(&mut child);
        let mut server = Server { child, out };
        let deadline = Instant::now() + READY_BOUND;
        let line = loop {
            if let Some(line) = server.out.find(READY_URL) {
                break line;
            }
            if let Some(status) = server.child.try_wait().expect("try_wait chan serve") {
                server.out.join_readers().await;
                panic!(
                    "chan serve exited before it was ready, {status:?}:\n{}",
                    server.out.dump()
                );
            }
            assert!(
                Instant::now() < deadline,
                "chan serve was not ready within {READY_BOUND:?}:\n{}",
                server.out.dump()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        Self {
            server,
            endpoint: Endpoint::parse(&line),
            round,
        }
    }
}

/// Kill `server` as a crash does and reap it. Asserts that it was running
/// until the kill and that its status is the kill's, then joins its output.
/// Returns the instant the kill was sent.
async fn crash(server: &mut Server) -> Instant {
    if let Some(status) = server.child.try_wait().expect("try_wait the server") {
        server.out.join_readers().await;
        panic!(
            "the server exited before its kill, {status:?}:\n{}",
            server.out.dump()
        );
    }
    server.child.kill().expect("kill the server");
    let killed_at = Instant::now();
    let deadline = killed_at + REAP_BOUND;
    let status = loop {
        if let Some(status) = server.child.try_wait().expect("try_wait the killed server") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the killed server was not reaped within {REAP_BOUND:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    server.out.join_readers().await;
    assert_killed(status, &server.out);
    killed_at
}

/// The status is SIGKILL's, not an exit of the server's own.
#[cfg(unix)]
fn assert_killed(status: ExitStatus, out: &Transcript) {
    use std::os::unix::process::ExitStatusExt;
    const SIGKILL: i32 = 9;
    assert_eq!(
        status.signal(),
        Some(SIGKILL),
        "the server's end was not the kill, {status:?}:\n{}",
        out.dump()
    );
}

/// The status is the exit code `Child::kill` hands `TerminateProcess`, 1.
/// The server was running just before the kill, which an exit of its own
/// with that code could not tell apart from it.
#[cfg(not(unix))]
fn assert_killed(status: ExitStatus, out: &Transcript) {
    assert_eq!(
        status.code(),
        Some(1),
        "the server's end was not the kill, {status:?}:\n{}",
        out.dump()
    );
}

// ---------------------------------------------------------------------------
// The page.
// ---------------------------------------------------------------------------

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A page attached to [`DOC`]: its socket, the text the server acknowledged
/// and the version and session object that text is at.
struct Page {
    socket: Socket,
    text: String,
    version: u64,
    epoch: String,
}

impl Page {
    /// A first attach: dial, hear the hello, and take the snapshot.
    async fn attach(endpoint: &Endpoint) -> (Self, Value) {
        let (mut socket, _) = tokio::time::timeout(
            FRAME_BOUND,
            tokio_tungstenite::connect_async_with_config(endpoint.doc_url(), None, true),
        )
        .await
        .expect("the document socket answers the dial within the bound")
        .expect("dial the document socket");
        let hello = next_frame(&mut socket).await;
        assert_eq!(hello["type"], "hello", "the first frame: {hello}");
        let snapshot = loop {
            let frame = next_frame(&mut socket).await;
            match frame["type"].as_str() {
                Some("snapshot") => break frame,
                Some("error" | "closed") => panic!("the attach was refused: {frame}"),
                _ => {}
            }
        };
        let page = Self {
            socket,
            text: snapshot["doc"]
                .as_str()
                .expect("the snapshot's text")
                .to_string(),
            version: snapshot["version"]
                .as_u64()
                .expect("the snapshot's version"),
            epoch: snapshot["epoch"]
                .as_str()
                .expect("the snapshot's session object")
                .to_string(),
        };
        (page, snapshot)
    }

    /// Send one push of `changes` on top of the acknowledged version.
    async fn send(&mut self, changes: Value) {
        let frame = json!({
            "type": "push",
            "version": self.version,
            "epoch": self.epoch,
            "updates": [{ "clientID": CLIENT_ID, "changes": changes }],
        });
        tokio::time::timeout(
            FRAME_BOUND,
            self.socket.send(Message::text(frame.to_string())),
        )
        .await
        .expect("a push is sent within the bound")
        .expect("send a push");
    }

    /// Wait for the answer to the push in flight, which must be `push-ok`.
    /// Returns the instant it arrived.
    async fn ack(&mut self) -> Instant {
        loop {
            let frame = next_frame(&mut self.socket).await;
            match frame["type"].as_str() {
                Some("push-ok") => {
                    let at = Instant::now();
                    assert_eq!(frame["epoch"], self.epoch.as_str(), "{frame}");
                    self.version = frame["version"].as_u64().expect("push-ok's version");
                    return at;
                }
                Some("push-stale" | "error" | "closed" | "removed") => {
                    panic!("the push was not acknowledged: {frame}")
                }
                _ => {}
            }
        }
    }

    /// Append `insert` at the end of the text, awaited to its `push-ok`.
    /// Returns the instant the `push-ok` arrived.
    async fn append(&mut self, insert: &str) -> Instant {
        self.send(append_changes(&self.text, insert)).await;
        let at = self.ack().await;
        self.text.push_str(insert);
        at
    }

    /// Delete the whole text, awaited to its `push-ok`.
    async fn clear(&mut self) {
        if self.text.is_empty() {
            return;
        }
        let len = self.text.encode_utf16().count();
        self.send(json!([[len]])).await;
        self.ack().await;
        self.text.clear();
    }
}

/// The next text frame, as JSON. A socket that ends or stays silent past the
/// bound fails the test.
async fn next_frame(socket: &mut Socket) -> Value {
    loop {
        let message = tokio::time::timeout(FRAME_BOUND, socket.next())
            .await
            .unwrap_or_else(|_| panic!("no frame within {FRAME_BOUND:?}"));
        match message {
            Some(Ok(Message::Text(text))) => {
                return serde_json::from_str(text.as_str()).expect("server frames are JSON")
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            other => panic!("the document socket ended or sent a non-text frame: {other:?}"),
        }
    }
}

/// The change set that appends `insert` to `text`: a retain of the text's
/// UTF-16 length, then an insertion whose lines hold no line break.
fn append_changes(text: &str, insert: &str) -> Value {
    let mut edit = vec![Value::from(0)];
    edit.extend(insert.split('\n').map(Value::from));
    match text.encode_utf16().count() {
        0 => json!([edit]),
        len => json!([len, edit]),
    }
}

// ---------------------------------------------------------------------------
// One test's run: a sandbox, its server, its page and what went wrong.
// ---------------------------------------------------------------------------

/// The output of a killed server, with the round whose restart started it.
struct Dead {
    round: Option<usize>,
    log: Transcript,
}

/// What a crash and restart leaves: the killed server and the snapshot of
/// the restarted server's first attach.
struct Restart {
    killed_at: Instant,
    dead: Dead,
    snapshot: Value,
}

struct Run {
    // Declared first so they drop first: the page and the server go before
    // the sandbox's directories are removed.
    page: Page,
    live: Live,
    root: PathBuf,
    /// The editor-session store, resolved from the sandboxed library once
    /// the first server has registered the root and died.
    store: Option<PathBuf>,
    failures: Vec<(Option<usize>, String)>,
    sandbox: Sandbox,
}

impl Run {
    /// A sandbox with [`DOC`] in its workspace, served and attached.
    async fn start() -> Self {
        let sandbox = Sandbox::new();
        let root = sandbox.workspace("notes");
        std::fs::write(root.join(DOC), FIRST_TEXT).expect("write the document");
        let live = Live::spawn(&sandbox, &root, None).await;
        let (page, snapshot) = Page::attach(&live.endpoint).await;
        assert_eq!(snapshot["path"], DOC, "{snapshot}");
        assert_eq!(page.text, FIRST_TEXT, "the first attach serves the file");
        Self {
            page,
            live,
            root,
            store: None,
            failures: Vec::new(),
            sandbox,
        }
    }

    /// Kill the server, run `before_restart` over the workspace root while
    /// no server runs, start a new serve over the same home and root, and
    /// attach to the document afresh. The restarted server must serve the
    /// same document path from a new session object.
    async fn crash_and_restart(
        &mut self,
        round: usize,
        before_restart: impl FnOnce(&Path),
    ) -> Restart {
        let killed_at = crash(&mut self.live.server).await;
        let dead = Dead {
            round: self.live.round,
            log: self.live.server.out.clone(),
        };
        if self.store.is_none() {
            self.store = Some(editor_sessions(&self.sandbox, &self.root));
        }
        before_restart(&self.root);
        let live = Live::spawn(&self.sandbox, &self.root, Some(round)).await;
        let (page, snapshot) = Page::attach(&live.endpoint).await;
        assert_eq!(
            snapshot["path"], DOC,
            "round {round}: the restarted server served another document: {snapshot}"
        );
        assert_ne!(
            page.epoch, self.page.epoch,
            "round {round}: the attach after the restart met the killed server's session"
        );
        self.live = live;
        self.page = page;
        Restart {
            killed_at,
            dead,
            snapshot,
        }
    }

    fn fail(&mut self, round: Option<usize>, message: String) {
        eprintln!("FAILED: {message}");
        self.failures.push((round, message));
    }

    /// Fail the round if the store set any file aside.
    fn check_set_aside(&mut self, round: usize) {
        let store = self.store.as_deref().expect("the store is resolved");
        let aside = set_aside(store);
        if !aside.is_empty() {
            self.fail(
                Some(round),
                format!("round {round}: the store set files aside: {aside:?}"),
            );
        }
    }

    /// Fail the round that started `dead` if its log says a load merged an
    /// outside edit.
    fn check_merge_log(&mut self, dead: &Dead) {
        if let Some(line) = dead.log.find(MERGE_LOG) {
            let server = match dead.round {
                Some(round) => format!("the server restarted in round {round}"),
                None => "the first server".to_string(),
            };
            self.fail(
                dead.round,
                format!("{server} logged a merge of an outside edit: {line}"),
            );
        }
    }

    /// Kill the last server, which ends the run's processes, and return its
    /// output.
    async fn end(&mut self) -> Dead {
        crash(&mut self.live.server).await;
        Dead {
            round: self.live.round,
            log: self.live.server.out.clone(),
        }
    }

    /// Fail the test if any round failed, naming how many rounds were red
    /// and each failure.
    fn verdict(self, rounds: usize) {
        if self.failures.is_empty() {
            return;
        }
        let mut red: Vec<usize> = self.failures.iter().filter_map(|(r, _)| *r).collect();
        red.sort_unstable();
        red.dedup();
        const LISTED: usize = 20;
        let listed: Vec<&str> = self
            .failures
            .iter()
            .take(LISTED)
            .map(|(_, message)| message.as_str())
            .collect();
        panic!(
            "{} of {rounds} rounds red, {} failures{}:\n{}",
            red.len(),
            self.failures.len(),
            if self.failures.len() > LISTED {
                format!(", the first {LISTED} listed")
            } else {
                String::new()
            },
            listed.join("\n")
        );
    }
}

/// The editor-session store of the workspace at `root`, as chan-workspace
/// derives it from the sandboxed library's registry. Read while no server
/// runs. It must sit inside the sandbox's chan home.
fn editor_sessions(sandbox: &Sandbox, root: &Path) -> PathBuf {
    let library = chan_workspace::Library::open_at(sandbox.chan_home.path().join("config.toml"))
        .expect("open the sandboxed library");
    let store = library
        .workspace_paths_for(root)
        .expect("the served root is registered in the sandboxed library")
        .editor_sessions;
    assert!(
        store.starts_with(sandbox.chan_home.path()),
        "the store {} is outside the sandbox",
        store.display()
    );
    store
}

/// Every file under the store's set-aside directory.
fn set_aside(store: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut dirs = vec![store.join(chan_workspace::sidecar_store::RECOVERY_SET_ASIDE)];
    while let Some(dir) = dirs.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("read {}: {e}", dir.display()),
        };
        for entry in entries {
            let entry = entry.expect("a set-aside entry");
            let path = entry.path();
            if entry
                .file_type()
                .expect("a set-aside entry's type")
                .is_dir()
            {
                dirs.push(path);
            } else {
                found.push(path.display().to_string());
            }
        }
    }
    found.sort();
    found
}

/// The two texts, whole when short, else from just before the byte where
/// they part.
fn compare(acknowledged: &str, served: &str) -> String {
    const WHOLE: usize = 240;
    const AROUND: usize = 60;
    if acknowledged.len() <= WHOLE && served.len() <= WHOLE {
        return format!("acknowledged {acknowledged:?}, served {served:?}");
    }
    let parted = acknowledged
        .char_indices()
        .zip(served.chars())
        .find(|((_, a), b)| a != b)
        .map(|((at, _), _)| at)
        .unwrap_or(acknowledged.len().min(served.len()));
    let mut from = parted.saturating_sub(AROUND);
    while !acknowledged.is_char_boundary(from) {
        from -= 1;
    }
    let clip = |text: &str| -> String {
        text.get(from..)
            .unwrap_or("")
            .chars()
            .take(2 * AROUND)
            .collect()
    };
    format!(
        "acknowledged {} bytes, served {} bytes, equal to byte {parted}; from byte {from}: \
         acknowledged {:?}, served {:?}",
        acknowledged.len(),
        served.len(),
        clip(acknowledged),
        clip(served)
    )
}

fn served_text(snapshot: &Value) -> &str {
    snapshot["doc"].as_str().expect("the snapshot's text")
}

/// The number of kills a test makes: the environment's, else its own.
fn rounds(default: usize) -> usize {
    match std::env::var(ROUNDS_VAR) {
        Ok(value) => value
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("{ROUNDS_VAR}={value:?} is not a count")),
        Err(_) => default,
    }
}

/// Run `test` within a bound that grows with its rounds; past it the test
/// fails, and its servers are killed as the run is dropped.
async fn bounded(rounds: usize, test: impl Future<Output = ()>) {
    let bound = Duration::from_secs(120) + Duration::from_secs(60) * rounds as u32;
    let started = Instant::now();
    tokio::time::timeout(bound, test)
        .await
        .unwrap_or_else(|_| panic!("the test did not end within {bound:?}"));
    eprintln!("{rounds} rounds in {:?}", started.elapsed());
}

/// The character typed `at` in a round: a letter, so a lost or reordered
/// one shows in the text.
fn letter(at: usize) -> char {
    char::from(b'a' + (at % 26) as u8)
}

/// Wait until `kill_after` past `acked_at`. A kill right after the
/// `push-ok` waits for nothing, not even the timer's next tick.
async fn wait_past(acked_at: Instant, kill_after: Duration) {
    if !kill_after.is_zero() {
        tokio::time::sleep_until(tokio::time::Instant::from_std(acked_at + kill_after)).await;
    }
}

// ---------------------------------------------------------------------------
// Typing: single characters, each acknowledged, then the kill.
// ---------------------------------------------------------------------------

const TYPED_PER_ROUND: usize = 6;

/// Type a round's characters, each awaited to its `push-ok`, kill
/// `kill_after` past the last `push-ok`, restart, and compare the restarted
/// server's text with the acknowledged text plus `claimed`, which only a
/// control sets: text the server never acknowledged.
async fn typing_round(run: &mut Run, round: usize, kill_after: Duration, claimed: &str) {
    let typing = Instant::now();
    let mut acked_at = typing;
    for at in 0..TYPED_PER_ROUND {
        let typed = letter(round * TYPED_PER_ROUND + at).to_string();
        acked_at = run.page.append(&typed).await;
    }
    let typed_in = acked_at.duration_since(typing);
    wait_past(acked_at, kill_after).await;
    let acknowledged = format!("{}{claimed}", run.page.text);
    let restart = run.crash_and_restart(round, |_| {}).await;
    let gap = restart.killed_at.duration_since(acked_at);
    let served = served_text(&restart.snapshot);
    if served == acknowledged {
        eprintln!(
            "round {round}: kept, typed in {typed_in:?}, killed {gap:?} after the last push-ok"
        );
    } else {
        let message = format!(
            "round {round}: the served text is not the acknowledged text, typed in \
             {typed_in:?}, killed {gap:?} after the last push-ok: {}",
            compare(&acknowledged, served)
        );
        run.fail(Some(round), message);
    }
    run.check_set_aside(round);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_acknowledged_character_survives_a_kill_right_after_its_push_ok() {
    let rounds = rounds(4);
    bounded(rounds, async {
        let mut run = Run::start().await;
        for round in 0..rounds {
            typing_round(&mut run, round, Duration::ZERO, "").await;
        }
        run.end().await;
        run.verdict(rounds);
    })
    .await;
}

/// Shows that the text check fails for a text the server never
/// acknowledged: the kill lands long after the flush, so the server holds
/// every acknowledged character, and the expectation claims one more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a control of the text check; run it with --ignored"]
#[should_panic(expected = "the served text is not the acknowledged text")]
async fn a_claim_of_one_unacknowledged_character_fails_the_text_check() {
    bounded(1, async {
        let mut run = Run::start().await;
        typing_round(&mut run, 0, Duration::from_secs(2), "!").await;
        run.end().await;
        run.verdict(1);
    })
    .await;
}

/// Type a few acknowledged characters, send one more push and kill before
/// its answer is read: the restarted server serves the acknowledged text
/// with or without that push, and sets nothing aside.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_unanswered_at_a_kill_survives_whole_or_not_at_all() {
    const ACKED_PER_ROUND: usize = 3;
    let rounds = rounds(4);
    bounded(rounds, async {
        let mut run = Run::start().await;
        for round in 0..rounds {
            let typing = Instant::now();
            let mut acked_at = typing;
            for at in 0..ACKED_PER_ROUND {
                let typed = letter(round * ACKED_PER_ROUND + at).to_string();
                acked_at = run.page.append(&typed).await;
            }
            let typed_in = acked_at.duration_since(typing);
            let acknowledged = run.page.text.clone();
            let unanswered = letter(round).to_ascii_uppercase().to_string();
            run.page
                .send(append_changes(&acknowledged, &unanswered))
                .await;
            let restart = run.crash_and_restart(round, |_| {}).await;
            let gap = restart.killed_at.duration_since(acked_at);
            let served = served_text(&restart.snapshot);
            let with = format!("{acknowledged}{unanswered}");
            if served == acknowledged || served == with {
                let kept = if served == with { "with" } else { "without" };
                eprintln!(
                    "round {round}: kept {kept} the unanswered push, typed in {typed_in:?}, \
                     killed {gap:?} after the last push-ok"
                );
            } else {
                let message = format!(
                    "round {round}: the served text is neither the acknowledged text nor it \
                     with the unanswered push {unanswered:?}, typed in {typed_in:?}, killed \
                     {gap:?} after the last push-ok: {}",
                    compare(&acknowledged, served)
                );
                run.fail(Some(round), message);
            }
            run.check_set_aside(round);
        }
        run.end().await;
        run.verdict(rounds);
    })
    .await;
}

// ---------------------------------------------------------------------------
// A kill across the flush.
// ---------------------------------------------------------------------------

const WORDS_PER_ROUND: usize = 3;

/// Where the kill of `round` of `rounds` lands past the last `push-ok`:
/// evenly from `start`, for the first round, to `end`, for the last.
fn spread(round: usize, rounds: usize, start: Duration, end: Duration) -> Duration {
    let span = (end - start).as_millis() as u64;
    let steps = rounds.max(2) as u64 - 1;
    start + Duration::from_millis(span * round as u64 / steps)
}

/// Push a round's words, each awaited, kill `kill_after` past the last
/// `push-ok`, restart and check the killed server's log, the snapshot's
/// conflict state and its text. With `outside_write` the file's first line
/// is changed while no server runs, which only a control does.
async fn flush_window_round(
    run: &mut Run,
    round: usize,
    kill_after: Duration,
    outside_write: bool,
) {
    let mut acked_at = Instant::now();
    for at in 0..WORDS_PER_ROUND {
        let word = format!(" {round}{}", letter(at));
        acked_at = run.page.append(&word).await;
    }
    wait_past(acked_at, kill_after).await;
    let acknowledged = run.page.text.clone();
    let restart = run
        .crash_and_restart(round, |root| {
            if outside_write {
                let path = root.join(DOC);
                let text = std::fs::read_to_string(&path).expect("read the document file");
                let edited = text.replacen("alpha", "ALPHA", 1);
                assert_ne!(edited, text, "the outside write changes the file");
                std::fs::write(&path, edited).expect("write the document file");
            }
        })
        .await;
    let gap = restart.killed_at.duration_since(acked_at);
    run.check_merge_log(&restart.dead);
    let mut kept = true;
    if restart.snapshot["conflicted"] != false {
        kept = false;
        let message = format!(
            "round {round}: the restarted server's snapshot is conflicted, killed {gap:?} after \
             the last push-ok: {}",
            restart.snapshot
        );
        run.fail(Some(round), message);
    }
    let served = served_text(&restart.snapshot);
    if served != acknowledged {
        kept = false;
        let message = format!(
            "round {round}: the served text is not the acknowledged text, killed {gap:?} after \
             the last push-ok: {}",
            compare(&acknowledged, served)
        );
        run.fail(Some(round), message);
    }
    if kept {
        eprintln!("round {round}: kept, killed {gap:?} after the last push-ok");
    }
    run.check_set_aside(round);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kill_across_the_flush_window_keeps_exactly_the_acknowledged_edits() {
    let rounds = rounds(FLUSH_WINDOW_KILLS).max(FLUSH_WINDOW_KILLS);
    bounded(rounds, async {
        let mut run = Run::start().await;
        for round in 0..rounds {
            let offset = spread(round, rounds, FLUSH_WINDOW_START, FLUSH_WINDOW_END);
            flush_window_round(&mut run, round, offset, false).await;
        }
        let last = run.end().await;
        run.check_merge_log(&last);
        run.verdict(rounds);
    })
    .await;
}

/// Shows that the log check reports a load that merged an outside edit: the
/// kill lands before the flush, and the file's first line changes before
/// the restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a control of the merge log check; run it with --ignored"]
#[should_panic(expected = "logged a merge of an outside edit")]
async fn an_outside_write_before_the_restart_fails_the_merge_log_check() {
    bounded(1, async {
        let mut run = Run::start().await;
        flush_window_round(&mut run, 0, Duration::from_millis(400), true).await;
        let last = run.end().await;
        run.check_merge_log(&last);
        run.verdict(1);
    })
    .await;
}

// ---------------------------------------------------------------------------
// Large pushes past the journal's bound.
// ---------------------------------------------------------------------------

/// About 100 KiB of text whose every line names its round, push and line,
/// so a lost, doubled or reordered push shows in the text. It starts a new
/// line unless it is the text's first.
fn large_insert(round: usize, push: usize, first: bool) -> String {
    const FILL: &str = " durable ack";
    let lines: Vec<String> = (0..LARGE_LINES)
        .map(|line| {
            let mut text = format!("r{round}p{push}l{line}:");
            while text.len() < LARGE_LINE_BYTES {
                text.push_str(FILL);
            }
            text.truncate(LARGE_LINE_BYTES);
            text
        })
        .collect();
    let body = lines.join("\n");
    if first {
        body
    } else {
        format!("\n{body}")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_pushes_past_the_journal_bound_survive_a_kill_across_the_record_rewrite() {
    let rounds = rounds(3);
    bounded(rounds, async {
        let mut run = Run::start().await;
        for round in 0..rounds {
            // Each round starts from an empty text, so the document's size
            // does not grow with the rounds.
            run.page.clear().await;
            let mut acked_at = Instant::now();
            for push in 0..LARGE_PUSHES {
                let insert = large_insert(round, push, run.page.text.is_empty());
                acked_at = run.page.append(&insert).await;
            }
            let offset = spread(round, rounds, Duration::ZERO, REWRITE_WINDOW);
            wait_past(acked_at, offset).await;
            let acknowledged = run.page.text.clone();
            let restart = run.crash_and_restart(round, |_| {}).await;
            let gap = restart.killed_at.duration_since(acked_at);
            let served = served_text(&restart.snapshot);
            if served == acknowledged {
                eprintln!(
                    "round {round}: kept {} bytes, killed {gap:?} after the last push-ok",
                    acknowledged.len()
                );
            } else {
                let message = format!(
                    "round {round}: the served text is not the acknowledged text, killed \
                     {gap:?} after the last push-ok: {}",
                    compare(&acknowledged, served)
                );
                run.fail(Some(round), message);
            }
            run.check_set_aside(round);
        }
        run.end().await;
        run.verdict(rounds);
    })
    .await;
}

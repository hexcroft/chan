//! A document edit the server acknowledged survives the server's crash.
//!
//! Each test runs real `chan serve` processes over one sandboxed home and one
//! workspace root, plays a page over the document socket (`/api/doc/ws`)
//! with a WebSocket client, crashes the server with `Child::kill` (SIGKILL on
//! Unix, `TerminateProcess` on Windows), starts a new `chan serve` over the
//! same home and root, and reads what a fresh attach serves. An echo already
//! commits the edit, even if the page never reads `push-ok`. A restart must
//! recover the text and its history together. An unanswered push may survive
//! whole or be missing.
//!
//! Every server runs in the sandbox `devserver_resilience.rs` uses: a cleared
//! environment rebuilt with the `CHAN_*` namespace removed, its own temporary
//! `CHAN_HOME`, `HOME`, runtime directory and `TMPDIR`, the desktop and
//! devserver handoffs off, `--port 0` and no browser. Every server is owned
//! by a [`Server`], whose `Drop` kills and reaps it, so a failing assertion
//! never strands one. On Windows the library is isolated by `CHAN_HOME`
//! alone, since a Windows profile is not found through `HOME`.
//!
//! The lineage cases have fixed crash points. The timing tests keep the
//! default run short. Set `CHAN_TEST_DURABLE_ACK_ROUNDS` to a positive count
//! for a longer run.
//! This process reads it, and no server sees it, since a child's `CHAN_*`
//! namespace is removed. Every round runs to its end and a test fails once,
//! at its end, naming every round that lost or changed text, so a long run
//! reports how many of its rounds were red.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime};

use futures::{FutureExt, SinkExt, StreamExt};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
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

/// The round count for timing tests, read by this process alone.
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

/// The large pushes of a rollover round that fill the journal, each
/// awaited. A round clears the text first, after which the journal holds a
/// small frame at most: two of these stay within its bound, and the round's
/// next large push carries it past.
const FILL_PUSHES: usize = 2;

/// The kills of the rollover arm in a default run.
const ROLLOVER_KILLS: usize = 6;

/// The shares, in percent, of the time from a rollover push's send to the
/// start of its record's write, as the last round saw it, after which a
/// round that kills by a delay kills: from well before the write to its
/// start.
const ROLLOVER_SPREAD: [u32; 4] = [50, 75, 90, 100];

/// The time from the send to the write's start assumed before a round has
/// seen one.
const FIRST_WRITE_GUESS: Duration = Duration::from_millis(5);

/// The kinds of the warnings a server's workspace info carries about
/// recovered text: kept in conflict with its file, kept as a draft because
/// its file is gone, or set aside as unusable.
const RECOVERY_WARNINGS: [&str; 3] = ["recovered_conflict", "recovered_draft", "unusable_recovery"];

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
            .env("RUST_LOG", "warn,chan_server::path_gate::doc_sessions=info")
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
        Self::spawn_capturing(sandbox, root, round, Transcript::capture).await
    }

    /// [`Self::spawn`], whose step right after the spawn is `capture`, the
    /// start of the threads that take the child's output; a test passes one
    /// that fails. A [`Spawned`] owns the child from its spawn until
    /// `capture` returns, then a [`Server`] does, so a failure at any point
    /// kills and reaps it.
    async fn spawn_capturing(
        sandbox: &Sandbox,
        root: &Path,
        round: Option<usize>,
        capture: impl FnOnce(&mut Child) -> Transcript,
    ) -> Self {
        let mut cmd = sandbox.command();
        cmd.arg("serve")
            .arg(root)
            // `--here` serves the path verbatim, sidestepping the
            // enclosing-VCS refusal in case the temp dir lands inside a
            // working tree.
            .arg("--here")
            .arg("--standalone")
            .args(["--port", "0", "--no-browser"]);
        let mut spawned = Spawned(Some(cmd.spawn().expect("spawn chan serve")));
        let out = capture(spawned.child());
        let mut server = spawned.into_server(out);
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

/// A spawned child that no [`Server`] owns yet. Dropping it kills and reaps
/// the child, so a failure between the spawn and the handover strands no
/// server.
struct Spawned(Option<Child>);

impl Spawned {
    fn child(&mut self) -> &mut Child {
        self.0
            .as_mut()
            .expect("a spawned child is held until its handover")
    }

    /// Hand the child to a [`Server`], whose `Drop` kills and reaps it from
    /// here on.
    fn into_server(mut self, out: Transcript) -> Server {
        let child = self.0.take().expect("a spawned child is handed over once");
        Server { child, out }
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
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

/// A failure in the step right after a serve's spawn, the start of the
/// threads that take its output, kills and reaps the child: once the
/// failure has ended the spawn, no child of that pid is left to this
/// process, running or unreaped. Unix alone, where `waitpid` tells a reaped
/// child from one still to reap.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_right_after_the_spawn_leaves_no_child() {
    use std::sync::atomic::{AtomicU32, Ordering};

    let sandbox = Sandbox::new();
    let root = sandbox.workspace("notes");
    let spawned = AtomicU32::new(0);
    let ended = std::panic::AssertUnwindSafe(Live::spawn_capturing(
        &sandbox,
        &root,
        None,
        |child: &mut Child| -> Transcript {
            spawned.store(child.id(), Ordering::SeqCst);
            panic!("the capture of the child's output fails");
        },
    ))
    .catch_unwind()
    .await;
    assert!(ended.is_err(), "the failed capture ends the spawn");
    let pid = spawned.load(Ordering::SeqCst);
    assert_ne!(pid, 0, "the failing step met the spawned child");
    assert_no_child(pid).await;
}

/// Wait, within [`REAP_BOUND`], until `pid` is no child of this process:
/// `waitpid` answers `ECHILD` once the child is killed and reaped. A child
/// still running at the bound, or exited and left unreaped, fails the test,
/// and is killed and reaped here first, so the failure strands nothing.
#[cfg(unix)]
async fn assert_no_child(pid: u32) {
    use rustix::io::Errno;
    use rustix::process::{kill_process, waitpid, Pid, Signal, WaitOptions};

    let child = i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .expect("a child's pid");
    let deadline = Instant::now() + REAP_BOUND;
    loop {
        match waitpid(Some(child), WaitOptions::NOHANG) {
            Err(error) if error == Errno::CHILD => return,
            Err(error) => panic!("waitpid {pid}: {error}"),
            Ok(Some((_, status))) => {
                panic!("the child {pid} had exited and was left unreaped: {status:?}")
            }
            Ok(None) if Instant::now() < deadline => {}
            Ok(None) => {
                let _ = kill_process(child, Signal::KILL);
                let _ = waitpid(Some(child), WaitOptions::empty());
                panic!("the child {pid} was still running {REAP_BOUND:?} after the failure");
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

// ---------------------------------------------------------------------------
// The page.
// ---------------------------------------------------------------------------

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A page attached to [`DOC`]: its socket, the text the server acknowledged
/// and the version and lineage that text is at.
struct Page {
    socket: Socket,
    text: String,
    version: u64,
    epoch: String,
}

impl Page {
    /// The attach answer must be the first frame after hello.
    async fn dial(endpoint: &Endpoint, query: &str) -> (Socket, Value) {
        let (mut socket, _) = tokio::time::timeout(
            FRAME_BOUND,
            tokio_tungstenite::connect_async_with_config(endpoint.doc_url() + query, None, true),
        )
        .await
        .expect("the document socket answers the dial within the bound")
        .expect("dial the document socket");
        let hello = next_frame(&mut socket).await;
        assert_eq!(hello["type"], "hello", "the first frame: {hello}");
        let answer = next_frame(&mut socket).await;
        (socket, answer)
    }

    /// A first attach starts from a snapshot.
    async fn attach(endpoint: &Endpoint, query: &str) -> (Self, Value) {
        let (socket, snapshot) = Self::dial(endpoint, query).await;
        assert_eq!(snapshot["type"], "snapshot", "{snapshot}");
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
                .expect("the snapshot's lineage")
                .to_string(),
        };
        (page, snapshot)
    }

    /// Send one push of `changes` on top of the acknowledged version.
    async fn send(&mut self, changes: Value) {
        self.send_updates(&[json!({ "clientID": CLIENT_ID, "changes": changes })])
            .await;
    }

    async fn send_updates(&mut self, updates: &[Value]) {
        let frame = json!({
            "type": "push",
            "version": self.version,
            "epoch": self.epoch,
            "updates": updates,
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
                Some("push-stale" | "push-failed" | "error" | "closed" | "removed") => {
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
        Self::start_with("").await
    }

    async fn named() -> Self {
        Self::start_with(&format!("&client={CLIENT_ID}")).await
    }

    async fn start_with(query: &str) -> Self {
        let sandbox = Sandbox::new();
        let root = sandbox.workspace("notes");
        std::fs::write(root.join(DOC), FIRST_TEXT).expect("write the document");
        let live = Live::spawn(&sandbox, &root, None).await;
        let (page, snapshot) = Page::attach(&live.endpoint, query).await;
        assert_eq!(snapshot["path"], DOC, "{snapshot}");
        assert_eq!(page.version, 0);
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
    /// attach to the document afresh.
    async fn crash_and_restart(
        &mut self,
        round: usize,
        before_restart: impl FnOnce(&Path),
    ) -> Restart {
        let (killed_at, dead) = self.kill_server().await;
        before_restart(&self.root);
        let snapshot = self.restart(Some(round)).await;
        Restart {
            killed_at,
            dead,
            snapshot,
        }
    }

    /// Kill the server as a crash does and, on the first kill, resolve the
    /// store while no server runs. Returns the instant of the kill and the
    /// killed server's output.
    async fn kill_server(&mut self) -> (Instant, Dead) {
        let killed_at = crash(&mut self.live.server).await;
        let dead = Dead {
            round: self.live.round,
            log: self.live.server.out.clone(),
        };
        if self.store.is_none() {
            self.store = Some(editor_sessions(&self.sandbox, &self.root));
        }
        (killed_at, dead)
    }

    /// Start a new serve over the same home and root, the restart of
    /// `round` (`None` before the first round), and attach to the document
    /// afresh. Returns the attach's snapshot.
    async fn restart(&mut self, round: Option<usize>) -> Value {
        let label = round.map_or_else(
            || "before the first round".to_string(),
            |round| format!("round {round}"),
        );
        let live = Live::spawn(&self.sandbox, &self.root, round).await;
        let (page, snapshot) = Page::attach(&live.endpoint, "").await;
        assert_eq!(
            snapshot["path"], DOC,
            "{label}: the restarted server served another document: {snapshot}"
        );
        // A never-edited file may have only an in-memory id.
        if self.page.version > 0 && page.epoch != self.page.epoch {
            self.fail(
                round,
                format!("{label}: restart lost the acknowledged lineage"),
            );
        }
        // Only one extra edit can be in flight at a timing test's kill.
        let expected = self.page.version + u64::from(page.text != self.page.text);
        if page.version != expected {
            self.fail(
                round,
                format!(
                    "{label}: expected version {expected}, served {}",
                    page.version
                ),
            );
        }
        self.live = live;
        self.page = page;
        snapshot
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
    let value = std::env::var_os(ROUNDS_VAR).map(|value| value.to_string_lossy().into_owned());
    parse_rounds(value.as_deref(), default).unwrap_or_else(|error| panic!("{error}"))
}

/// The count `value` sets, or `default` where it is unset. A count is a
/// positive whole number: a test of no round would pass having proven
/// nothing.
fn parse_rounds(value: Option<&str>, default: usize) -> Result<usize, String> {
    let Some(value) = value else {
        return Ok(default);
    };
    match value.trim().parse::<usize>() {
        Ok(0) => Err(format!(
            "{ROUNDS_VAR}={value:?} asks for no round, and a test of no round proves nothing"
        )),
        Ok(count) => Ok(count),
        Err(_) => Err(format!("{ROUNDS_VAR}={value:?} is not a positive count")),
    }
}

#[test]
fn a_round_count_is_a_positive_number() {
    assert_eq!(parse_rounds(None, 4), Ok(4), "unset gives the default");
    assert_eq!(parse_rounds(Some("1"), 4), Ok(1));
    assert_eq!(parse_rounds(Some("200"), 4), Ok(200));
    for refused in ["0", "-1", "many", ""] {
        let error = parse_rounds(Some(refused), 4)
            .expect_err(&format!("{ROUNDS_VAR}={refused:?} is refused"));
        assert!(
            error.contains(ROUNDS_VAR),
            "the refusal names the variable: {error}"
        );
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
// Lineage on the first socket opened after a kill.
// ---------------------------------------------------------------------------

fn named_base(epoch: &str, version: u64, text: &str) -> String {
    let hash = Sha256::digest(text.as_bytes());
    format!("&client={CLIENT_ID}&epoch={epoch}&version={version}&base_sha256={hash:x}")
}

fn numbered(seq: u64, changes: Value) -> Value {
    json!({ "clientID": CLIENT_ID, "seq": seq, "changes": changes })
}

fn updates_frame(epoch: &str, version: u64, updates: &[Value]) -> Value {
    json!({ "type": "updates", "epoch": epoch, "version": version, "updates": updates })
}

impl Page {
    /// Stop reading at the echo so a crash need not wait for push-ok.
    async fn echo(&mut self, updates: &[Value]) {
        self.send_updates(updates).await;
        loop {
            let frame = next_frame(&mut self.socket).await;
            match frame["type"].as_str() {
                Some("flush" | "conflict" | "cursor-gone") => continue,
                _ => {
                    assert_eq!(frame, updates_frame(&self.epoch, self.version, updates));
                    break;
                }
            }
        }
    }
}

impl Run {
    /// Leave the first dial to the caller. A prior anonymous attach would
    /// exercise recovery on a different request from the resume.
    async fn reopen(&mut self) {
        self.live = Live::spawn(&self.sandbox, &self.root, None).await;
    }

    fn store(&self) -> &Path {
        self.store.as_deref().expect("the store is resolved")
    }

    fn lineage(&self) -> PathBuf {
        self.store().join("lineage/f").join(DOC)
    }

    async fn resume(&self, epoch: &str, version: u64, text: &str, updates: &[Value]) -> Socket {
        let query = named_base(epoch, version, text);
        let (socket, answer) = Page::dial(&self.live.endpoint, &query).await;
        assert_eq!(answer, updates_frame(epoch, version, updates));
        socket
    }

    async fn reset(
        &self,
        query: &str,
        reason: &str,
        landed: Value,
        version: u64,
        text: &str,
    ) -> Page {
        let (page, snapshot) = Page::attach(&self.live.endpoint, query).await;
        assert_eq!(snapshot["path"], DOC);
        assert_eq!(snapshot["reset"], reason, "{snapshot}");
        assert_eq!(snapshot["landed"], landed, "{snapshot}");
        assert_eq!(page.version, version);
        assert_eq!(page.text, text);
        page
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lineage_an_unnumbered_first_echo_resumes_after_a_kill() {
    bounded(1, async {
        let mut run = Run::start().await;
        let updates =
            [json!({ "clientID": CLIENT_ID, "changes": append_changes(FIRST_TEXT, "!") })];
        run.page.echo(&updates).await;
        run.kill_server().await;
        run.reopen().await;
        let epoch = &run.page.epoch;
        let query = format!("&epoch={epoch}&version=0");
        let (_socket, answer) = Page::dial(&run.live.endpoint, &query).await;
        assert_eq!(answer, updates_frame(epoch, 0, &updates));
        let (_socket, answer) =
            Page::dial(&run.live.endpoint, &format!("&epoch={epoch}&version=1")).await;
        assert_eq!(answer, updates_frame(epoch, 1, &[]));
        run.end().await;
    })
    .await;
}

/// The middle update retains the entire document. Its receipt and its
/// position in the log matter even though the text is unchanged.
fn edits() -> [Value; 3] {
    [
        numbered(7, json!([[FIRST_TEXT.encode_utf16().count(), "hello"]])),
        numbered(8, json!([5])),
        numbered(9, append_changes("hello", "!")),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lineage_a_kill_after_the_first_numbered_echo_preserves_the_receipt() {
    bounded(1, async {
        let mut run = Run::named().await;
        let epoch = run.page.epoch.clone();
        let edits = edits();
        run.page.echo(&edits[..1]).await;
        run.kill_server().await;
        run.reopen().await;
        let _base = run.resume(&epoch, 0, FIRST_TEXT, &edits[..1]).await;
        let _head = run.resume(&epoch, 1, "hello", &[]).await;
        let query = named_base(&epoch, 1, "hello") + "&snapshot=1";
        let page = run.reset(&query, "gap", json!(7), 1, "hello").await;
        assert_eq!(page.epoch, epoch);
        run.end().await;
    })
    .await;
}

/// Kill with a one-update record and a two-update journal. Reading the
/// cache on both sides of the append catches a rewrite even if a restarted
/// server could reconstruct the same head from its journal.
async fn killed_append() -> Run {
    // Resolve the store while the unedited server is down. The first edit
    // and its journal append can then run in one uninterrupted session.
    let mut run = Run::start().await;
    run.kill_server().await;
    run.reopen().await;
    let (page, _) = Page::attach(&run.live.endpoint, &format!("&client={CLIENT_ID}")).await;
    run.page = page;
    let edits = edits();
    let dir = records_dir(run.store());
    let tail = run.lineage().join("tail");
    run.page.echo(&edits[..1]).await;
    run.page.ack().await;
    assert_eq!(run.page.version, 1);
    let before = std::fs::read(&tail).expect("the first record's cache");
    let owner = read_record(&dir)
        .expect("the first record")
        .0
        .expect("the record names a journal");
    run.page.echo(&edits[1..]).await;
    run.kill_server().await;
    assert_eq!(
        std::fs::read(&tail).expect("the cache after append"),
        before
    );
    assert_eq!(read_record(&dir), Some((Some(owner), "hello".to_owned())));
    assert!(dir.join(format!("{DOC}.journal")).is_file());
    run
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lineage_an_append_echo_preserves_the_record_tail_and_replays_through_a_rebase() {
    bounded(2, async {
        let mut run = killed_append().await;
        let epoch = run.page.epoch.clone();
        let dir = records_dir(run.store());
        let old = read_record(&dir).expect("the record before replay").0;
        run.reopen().await;
        let mut history = edits().to_vec();
        let _base = run.resume(&epoch, 0, FIRST_TEXT, &history).await;
        let _head = run.resume(&epoch, 3, "hello!", &[]).await;
        let query = named_base(&epoch, 3, "hello!") + "&snapshot=1";
        run.page = run.reset(&query, "gap", json!(9), 3, "hello!").await;
        assert_eq!(run.page.epoch, epoch);

        // The journal belongs to the killed process. A further push must
        // make a new record, preserving both halves of the resumed suffix.
        history.push(numbered(10, append_changes("hello!", "?")));
        run.page.echo(&history[3..]).await;
        run.kill_server().await;
        let (owner, text) = read_record(&dir).expect("a rebase over the foreign journal");
        assert!(owner.is_some());
        assert_ne!(owner, old);
        assert_eq!(text, "hello!?");
        run.reopen().await;
        let _base = run.resume(&epoch, 0, FIRST_TEXT, &history).await;
        let _head = run.resume(&epoch, 4, "hello!?", &[]).await;
        run.end().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lineage_a_kill_after_journal_overflow_preserves_the_trimmed_suffix() {
    bounded(1, async {
        let mut run = Run::named().await;
        let epoch = run.page.epoch.clone();
        // Each batch fits independently. Together they exceed both the
        // journal and the cache, so only the last update can be resumed.
        let before = "a".repeat(132 * 1024);
        let after = "b".repeat(before.len());
        let first = numbered(8, json!([[5, before]]));
        let last = [numbered(9, json!([[before.len(), after]]))];
        run.page.echo(&edits()[..1]).await;
        run.page.ack().await;
        run.page.echo(&[first]).await;
        run.page.ack().await;
        run.page.echo(&last).await;
        run.kill_server().await;
        let pair = read_json(&records_dir(run.store()).join(format!("{DOC}.json")));
        assert_eq!(pair["authority_version"], 3);
        let tail = read_json(&run.lineage().join("tail"));
        assert_eq!(tail["base"], 2);
        run.reopen().await;
        let _base = run.resume(&epoch, 2, &before, &last).await;
        let _head = run.resume(&epoch, 3, &after, &[]).await;
        let page = run
            .reset(&named_base(&epoch, 1, "hello"), "gap", json!(9), 3, &after)
            .await;
        assert_eq!(page.epoch, epoch);
        run.end().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lineage_a_missing_or_torn_tail_resumes_at_the_record_after_a_kill() {
    bounded(2, async {
        for missing in [true, false] {
            let mut run = killed_append().await;
            let epoch = run.page.epoch.clone();
            let tail = run.lineage().join("tail");
            if missing {
                std::fs::remove_file(tail).expect("drop the cache");
            } else {
                std::fs::write(tail, b"{").expect("tear the cache");
            }
            run.reopen().await;
            let _base = run.resume(&epoch, 1, "hello", &edits()[1..]).await;
            let page = run
                .reset(
                    &named_base(&epoch, 0, FIRST_TEXT),
                    "gap",
                    json!(9),
                    3,
                    "hello!",
                )
                .await;
            assert_eq!(page.epoch, epoch);
            assert!(set_aside(run.store()).is_empty());
            run.end().await;
        }
    })
    .await;
}

fn read_json(path: &Path) -> Value {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("decode {}: {e}", path.display()))
}

/// A fresh history over unwritten work starts at zero. The file on disk
/// cannot at the same time be that zero's checkpoint.
fn check_unwritten(run: &Run, epoch: &str, text: &str, state: &str) {
    let pair = read_json(&records_dir(run.store()).join(format!("{DOC}.json")));
    assert_eq!(pair["authority"], text);
    assert_eq!(pair["authority_version"], 0);
    assert_eq!(pair["lifecycle"]["state"], state);
    assert_eq!(pair["baseline"]["authority_version"], 0);
    if state == "conflicted" {
        assert_eq!(pair["lifecycle"]["conflict"]["authority_version"], 0);
    }
    let owner = pair["journal"].as_str().expect("a new journal owner");
    let record = read_json(&run.lineage().join("record"));
    let image = record["images"]
        .as_array()
        .expect("images")
        .iter()
        .find(|image| image["owner"] == owner)
        .expect("the image selected by the recovery record");
    assert_eq!(image["id"], epoch);
    assert_eq!(image["version"], 0);
    assert_eq!(image["receipts"], json!({}));
    assert_eq!(image["eviction_floor"], 0);
    let checkpoint = image.get("checkpoint").expect("checkpoint field");
    assert!(
        checkpoint.is_null() || checkpoint.get("version") == Some(&Value::Null),
        "{checkpoint}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lineage_a_kill_after_lost_keeps_the_rotation_and_forgets_old_receipts() {
    bounded(3, async {
        for (version, text, suffix) in [
            (3, "wrong", "&snapshot=1"),
            (4, "hello!", ""),
            (2, "hello", ""),
        ] {
            let mut run = Run::named().await;
            let old = run.page.epoch.clone();
            run.page.echo(&edits()).await;
            run.page.ack().await;
            assert_eq!(run.page.version, 3);
            // Version two lies inside the batch. Even the right text there
            // has no stored hash against which the server can verify it.
            let query = named_base(&old, version, text) + suffix;
            let rotated = run
                .reset(&query, "lost", json!("unknown"), 0, "hello!")
                .await;
            run.kill_server().await;
            assert_ne!(rotated.epoch, old);
            check_unwritten(&run, &rotated.epoch, "hello!", "dirty");
            run.reopen().await;
            let redial = run
                .reset(
                    &named_base(&old, 3, "hello!"),
                    "lineage",
                    json!(0),
                    0,
                    "hello!",
                )
                .await;
            assert_eq!(redial.epoch, rotated.epoch);
            let _current = run.resume(&rotated.epoch, 0, "hello!", &[]).await;
            run.end().await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lineage_missing_or_damaged_metadata_preserves_journal_text_after_a_kill() {
    bounded(2, async {
        for missing in [true, false] {
            let mut run = killed_append().await;
            let old = run.page.epoch.clone();
            let path = run.lineage().join("record");
            if missing {
                std::fs::remove_file(&path).expect("drop lineage record");
            } else {
                let mut record = read_json(&path);
                let checksum = "0".repeat(64);
                assert_ne!(record["sha256"], checksum);
                record["sha256"] = json!(checksum);
                std::fs::write(&path, record.to_string()).expect("corrupt image checksum");
            }
            run.reopen().await;
            let page = run
                .reset(
                    &named_base(&old, 3, "hello!"),
                    "lineage",
                    json!(0),
                    0,
                    "hello!",
                )
                .await;
            run.kill_server().await;
            assert_ne!(page.epoch, old);
            check_unwritten(&run, &page.epoch, "hello!", "dirty");
            assert!(set_aside(run.store()).is_empty(), "the journal is valid");
            run.reopen().await;
            let _current = run.resume(&page.epoch, 0, "hello!", &[]).await;
            run.end().await;
        }
    })
    .await;
}

/// Receiving flush does not prove that the recovery pair is gone. A named
/// registration waits for the flusher's slot, and the stopped store proves
/// the clean image actually stands alone.
async fn killed_clean() -> Run {
    let mut run = Run::named().await;
    run.page.echo(&edits()[..1]).await;
    run.page.ack().await;
    let flush = next_frame(&mut run.page.socket).await;
    assert_eq!(flush["type"], "flush", "{flush}");
    assert_eq!(flush["dirty"], false, "{flush}");
    let _current = run.resume(&run.page.epoch, 1, "hello", &[]).await;
    run.kill_server().await;
    check_clean(&run, 1, "hello");
    run
}

fn check_clean(run: &Run, version: u64, text: &str) {
    let dir = records_dir(run.store());
    assert!(read_record(&dir).is_none());
    assert!(!dir
        .join(format!("{DOC}.journal"))
        .try_exists()
        .expect("probe journal"));
    let record = read_json(&run.lineage().join("record"));
    let clean = record["images"]
        .as_array()
        .expect("images")
        .iter()
        .find(|image| image.get("owner") == Some(&Value::Null))
        .expect("clean image");
    assert_eq!(clean["id"], run.page.epoch);
    assert_eq!(clean["version"], version);
    assert_eq!(clean["checkpoint"]["version"], version);
    assert_eq!(
        clean["checkpoint"]["sha256"],
        format!("{:x}", Sha256::digest(text.as_bytes()))
    );
    assert_eq!(
        std::fs::read_to_string(run.root.join(DOC)).expect("the published file"),
        text
    );
}

fn set_mtime(path: &Path, time: SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .expect("open to stamp")
        .set_modified(time)
        .expect("stamp the file");
    let actual = std::fs::metadata(path)
        .expect("stamped file")
        .modified()
        .expect("file mtime");
    assert_eq!(
        actual, time,
        "the filesystem must preserve the test timestamp"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lineage_a_same_stat_offline_edit_advances_once_across_kills() {
    bounded(3, async {
        let mut run = killed_clean().await;
        let epoch = run.page.epoch.clone();
        run.reopen().await;
        let _base = run.resume(&epoch, 0, FIRST_TEXT, &edits()[..1]).await;
        let _head = run.resume(&epoch, 1, "hello", &[]).await;
        run.kill_server().await;

        let path = run.root.join(DOC);
        let saved = std::fs::metadata(&path)
            .expect("the clean file")
            .modified()
            .expect("saved time");
        std::fs::write(&path, "HELLO").expect("an offline edit of equal length");
        set_mtime(&path, saved);
        run.reopen().await;
        let old = named_base(&epoch, 1, "hello");
        let page = run.reset(&old, "gap", json!(7), 2, "HELLO").await;
        assert_eq!(page.epoch, epoch);
        run.kill_server().await;
        check_clean(&run, 2, "HELLO");

        set_mtime(&path, saved + Duration::from_secs(10));
        run.reopen().await;
        let _head = run.resume(&epoch, 2, "HELLO", &[]).await;
        let page = run.reset(&old, "gap", json!(7), 2, "HELLO").await;
        assert_eq!(page.epoch, epoch);
        run.end().await;
    })
    .await;
}

/// Send `text` as a multipart upload that replaces [`DOC`] on the server at
/// `endpoint`, and answer its status and its body, as JSON where it is JSON.
async fn upload_replacing(endpoint: &Endpoint, text: &str) -> (u16, Value) {
    const BOUNDARY: &str = "durable-ack-upload";
    let token = endpoint
        .token
        .as_deref()
        .map(|token| format!("?t={token}"))
        .unwrap_or_default();
    let url = format!(
        "http://{}{}/api/fs/upload{token}",
        endpoint.authority, endpoint.prefix
    );
    let body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"path\"\r\n\r\n{DOC}\r\n\
         --{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
         filename=\"{DOC}\"\r\n\r\n{text}\r\n--{BOUNDARY}--\r\n"
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(FRAME_BOUND)
        .build()
        .expect("an HTTP client");
    let response = client
        .post(&url)
        .header(
            reqwest::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(body)
        .send()
        .await
        .expect("POST the upload");
    let status = response.status().as_u16();
    let body = response.text().await.expect("the upload's answer");
    // An answer that is not JSON is kept as its text, for a failure's words.
    let answer = serde_json::from_str(&body).unwrap_or(Value::String(body));
    (status, answer)
}

/// A replacing upload of the document's file that was answered 200 is in
/// the store and in the file before its answer: a kill right after the
/// answer loses nothing of it, and the restart serves the upload's text at
/// the upload's version of the same history.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lineage_a_replacing_upload_answered_ok_survives_a_kill() {
    bounded(1, async {
        let mut run = Run::start().await;
        let text = format!("{FIRST_TEXT}uploaded\n");
        let (status, answer) = upload_replacing(&run.live.endpoint, &text).await;
        assert_eq!(
            (status, &answer["path"], &answer["size"]),
            (200, &json!(DOC), &json!(text.len())),
            "{answer}"
        );
        // The attached page hears the upload as its history's next version.
        let heard = next_frame(&mut run.page.socket).await;
        assert_eq!(
            (
                &heard["type"],
                &heard["version"],
                &heard["updates"][0]["clientID"]
            ),
            (&json!("updates"), &json!(0), &json!("$http")),
            "{heard}"
        );
        run.page.epoch = heard["epoch"]
            .as_str()
            .expect("the update names its history")
            .to_string();
        run.page.version = 1;
        run.page.text.clone_from(&text);
        run.kill_server().await;
        check_clean(&run, 1, &text);
        let snapshot = run.restart(None).await;
        assert_eq!(
            (
                run.page.version,
                run.page.text.as_str(),
                served_text(&snapshot)
            ),
            (1, text.as_str(), text.as_str()),
            "the restart serves the upload's text at the upload's version"
        );
        run.end().await;
        run.verdict(1);
    })
    .await;
}

/// Post `body` to the sync route of the server at `endpoint`: its status and
/// its answer, as JSON where it is JSON.
async fn sync(endpoint: &Endpoint, body: &Value) -> (u16, Value) {
    let token = endpoint
        .token
        .as_deref()
        .map(|token| format!("?t={token}"))
        .unwrap_or_default();
    let url = format!(
        "http://{}{}/api/doc/sync{token}",
        endpoint.authority, endpoint.prefix
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(FRAME_BOUND)
        .build()
        .expect("an HTTP client");
    let response = client
        .post(&url)
        .json(body)
        .send()
        .await
        .expect("POST the sync");
    let status = response.status().as_u16();
    let body = response.text().await.expect("the sync's answer");
    // An answer that is not JSON is kept as its text, for a failure's words.
    let answer = serde_json::from_str(&body).unwrap_or(Value::String(body));
    (status, answer)
}

/// A push sent over the sync route and answered 200 is in the store before
/// its answer: a kill right after the answer loses nothing of it, and a named
/// attach of the same client at the version before the push hears the push
/// as landed, its own entry on a resume and its number as the receipt on a
/// reset, with nothing left to ask.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lineage_a_push_over_sync_answered_ok_survives_a_kill() {
    bounded(1, async {
        let mut run = Run::start().await;
        let epoch = run.page.epoch.clone();
        let edit = numbered(1, append_changes(FIRST_TEXT, "synced\n"));
        let hash = Sha256::digest(FIRST_TEXT.as_bytes());
        let (status, answer) = sync(
            &run.live.endpoint,
            &json!({
                "path": DOC, "w": "durable-sync", "client": CLIENT_ID,
                "epoch": epoch, "version": 0, "base_sha256": format!("{hash:x}"),
                "push": {"type": "push", "version": 0, "epoch": epoch, "updates": [edit]},
            }),
        )
        .await;
        let frames = answer["frames"].as_array().cloned().unwrap_or_default();
        assert_eq!(
            (
                status,
                frames.first(),
                frames.last(),
                frames
                    .iter()
                    .filter(|frame| frame["type"] == "error")
                    .count()
            ),
            (
                200,
                Some(&json!({"type": "hello", "caps": ["durable-ack", "lineage"]})),
                Some(&json!({"type": "push-ok", "version": 1, "epoch": epoch})),
                0
            ),
            "{answer}"
        );
        run.kill_server().await;
        run.reopen().await;
        let text = format!("{FIRST_TEXT}synced\n");
        let _resumed = run
            .resume(&epoch, 0, FIRST_TEXT, std::slice::from_ref(&edit))
            .await;
        let query = named_base(&epoch, 0, FIRST_TEXT) + "&snapshot=1";
        let page = run.reset(&query, "gap", json!(1), 1, &text).await;
        assert_eq!(page.epoch, epoch);
        run.end().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lineage_legacy_unwritten_records_never_select_a_stale_clean_image() {
    // Stable recovery hashes for "hello" and the empty string.
    const HELLO: u64 = 0xa430_d846_80aa_bd0b;
    const EMPTY: u64 = 0xcbf2_9ce4_8422_2325;
    bounded(2, async {
        for conflicted in [false, true] {
            let mut run = killed_clean().await;
            let old = run.page.epoch.clone();
            let (baseline, hash, lifecycle) = if conflicted {
                ("", EMPTY, json!({"state": "conflicted", "conflict": {
                    "id": "doc-1", "baseline_version": EMPTY, "disk_version": HELLO,
                    "authority_version": 1, "disk_mtime_ns": null
                }}))
            } else {
                ("hello", HELLO, json!({"state": "dirty"}))
            };
            // The version deliberately matches the stale clean image. An
            // omitted journal on unwritten work cannot select a null owner.
            let record = json!({
                "format": 1, "kind": "document", "path": DOC, "authority": "local",
                "authority_version": 1, "write_budget": 1024, "flushed_mtime_ns": null,
                "baseline": { "content": baseline, "content_hash": hash, "mtime_ns": null, "authority_version": 0 },
                "lifecycle": lifecycle
            });
            let dir = records_dir(run.store());
            std::fs::create_dir_all(&dir).expect("the legacy store");
            std::fs::write(dir.join(format!("{DOC}.json")), record.to_string()).expect("the legacy record");
            run.reopen().await;
            let page = run.reset(&named_base(&old, 1, "hello"), "lineage", json!(0), 0, "local").await;
            run.kill_server().await;
            assert_ne!(page.epoch, old);
            check_unwritten(&run, &page.epoch, "local", lifecycle["state"].as_str().expect("state"));
            run.reopen().await;
            let _current = run.resume(&page.epoch, 0, "local", &[]).await;
            let (_, snapshot) = Page::attach(&run.live.endpoint, "").await;
            assert_eq!(snapshot["conflicted"], conflicted);
            assert_eq!(snapshot["doc"], "local");
            assert!(snapshot.get("landed").is_none());
            assert!(snapshot.get("reset").is_none());
            if conflicted {
                let query = named_base(&page.epoch, 1, "local");
                let rotated = run.reset(&query, "lost", json!("unknown"), 0, "local").await;
                run.kill_server().await;
                assert_ne!(rotated.epoch, page.epoch);
                check_unwritten(&run, &rotated.epoch, "local", "conflicted");
                run.reopen().await;
                let _current = run.resume(&rotated.epoch, 0, "local", &[]).await;
            }
            run.end().await;
        }
    })
    .await;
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

// ---------------------------------------------------------------------------
// A kill while the record is rewritten.
// ---------------------------------------------------------------------------

/// The store's directory of document records, where a record and its
/// journal sit side by side.
fn records_dir(store: &Path) -> PathBuf {
    store
        .join(chan_workspace::sidecar_store::RECOVERY_RECORDS)
        .join("documents")
}

/// What the test sees of the document's record from outside the server.
struct RecordLook {
    /// The record's length and modification time, `None` while no record is
    /// at its name. A rewrite renames a new file over the name, which
    /// changes both.
    stamp: Option<(u64, SystemTime)>,
    /// The names in the records directory other than the record's and its
    /// journal's. A record is written into a new file there before it is
    /// renamed over its name, so a name here that was not there before a
    /// push is a write that began after it.
    others: BTreeSet<OsString>,
}

impl RecordLook {
    fn take(dir: &Path) -> Self {
        let record = OsString::from(format!("{DOC}.json"));
        let journal = OsString::from(format!("{DOC}.journal"));
        let stamp = match std::fs::symlink_metadata(dir.join(&record)) {
            Ok(meta) => Some((
                meta.len(),
                meta.modified().expect("the record's modification time"),
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => panic!("look at the record in {}: {e}", dir.display()),
        };
        let others = match std::fs::read_dir(dir) {
            Ok(entries) => entries
                .map(|entry| entry.expect("a records directory entry").file_name())
                .filter(|name| *name != record && *name != journal)
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
            Err(e) => panic!("read {}: {e}", dir.display()),
        };
        Self { stamp, others }
    }

    /// Whether a new name is beside the record that was not there `before`.
    fn new_beside(&self, before: &Self) -> bool {
        !self.others.is_subset(&before.others)
    }

    /// Whether a name beside the record that was not there `before` holds
    /// bytes: a write's own file once it fills, and not the empty file a
    /// write first makes and removes there to prove the directory takes one.
    fn filling_since(&self, before: &Self, dir: &Path) -> bool {
        self.others
            .difference(&before.others)
            .any(|name| std::fs::symlink_metadata(dir.join(name)).is_ok_and(|meta| meta.len() > 0))
    }

    /// The names beside the record that were not there `before`.
    fn new_names(&self, before: &Self) -> Vec<String> {
        self.others
            .difference(&before.others)
            .map(|name| name.to_string_lossy().into_owned())
            .collect()
    }
}

/// The record at its name: the journal id it names and its text. `None`
/// while no record is there.
fn read_record(dir: &Path) -> Option<(Option<String>, String)> {
    let bytes = match std::fs::read(dir.join(format!("{DOC}.json"))) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => panic!("read the record in {}: {e}", dir.display()),
    };
    let record: Value = serde_json::from_slice(&bytes).expect("the record is JSON");
    Some((
        record["journal"].as_str().map(str::to_string),
        record["authority"]
            .as_str()
            .expect("the record's text")
            .to_string(),
    ))
}

/// Whether `frame` answers the push in flight: its `push-ok`, or a refusal.
fn answers_the_push(frame: &Value) -> bool {
    matches!(
        frame["type"].as_str(),
        Some("push-ok" | "push-stale" | "error" | "closed" | "removed")
    )
}

/// The answer to the push in flight among the frames a killed server sent
/// before it died, which stay readable on the page's socket until it ends.
async fn answer_left_on(socket: &mut Socket) -> Option<Value> {
    loop {
        let message = tokio::time::timeout(FRAME_BOUND, socket.next())
            .await
            .unwrap_or_else(|_| {
                panic!("the killed server's socket did not end within {FRAME_BOUND:?}")
            });
        match message {
            Some(Ok(Message::Text(text))) => {
                let frame: Value =
                    serde_json::from_str(text.as_str()).expect("server frames are JSON");
                if answers_the_push(&frame) {
                    return Some(frame);
                }
            }
            Some(Ok(_)) => {}
            Some(Err(_)) | None => return None,
        }
    }
}

/// The recovery warnings of the server at `endpoint`, from its workspace
/// info (`GET /api/workspace`).
async fn recovery_warnings(client: &reqwest::Client, endpoint: &Endpoint) -> Vec<Value> {
    let token = endpoint
        .token
        .as_deref()
        .map(|token| format!("?t={token}"))
        .unwrap_or_default();
    let url = format!(
        "http://{}{}/api/workspace{token}",
        endpoint.authority, endpoint.prefix
    );
    let response = client
        .get(&url)
        .send()
        .await
        .expect("GET the workspace info");
    let status = response.status();
    let body = response.text().await.expect("the workspace info's body");
    assert!(
        status.is_success(),
        "GET /api/workspace answered {status}: {body}"
    );
    let info: Value = serde_json::from_str(&body).expect("the workspace info is JSON");
    info["warnings"]
        .as_array()
        .expect("the workspace info's warnings")
        .iter()
        .filter(|warning| {
            warning["kind"]
                .as_str()
                .is_some_and(|kind| RECOVERY_WARNINGS.contains(&kind))
        })
        .cloned()
        .collect()
}

/// When a rollover round kills the server, counted from the send of the
/// push that carries the journal past its bound.
#[derive(Clone, Copy, Debug)]
enum KillAt {
    /// As soon as the new record's own file is seen filling beside the
    /// record, or a new record at its name. The empty file a write first
    /// makes and removes there does not count: a kill after it and before
    /// the record's own file leaves nothing of the rewrite in the store.
    WriteSeen,
    /// As soon as a new record is seen at its name.
    RecordSeen,
    /// After this share, in percent, of the time from the send to the
    /// write's start that the last round saw.
    Share(u32),
    /// Once the push's answer is read, after any rewrite has ended: a
    /// control's.
    Answered,
}

/// The kill of rollover round `round`: by turns as soon as the write is
/// seen, as soon as the new record is seen, and after a delay from
/// [`ROLLOVER_SPREAD`].
fn rollover_kill(round: usize) -> KillAt {
    match round % 3 {
        0 => KillAt::WriteSeen,
        1 => KillAt::RecordSeen,
        _ => KillAt::Share(ROLLOVER_SPREAD[round / 3 % ROLLOVER_SPREAD.len()]),
    }
}

/// Where a rollover round's kill landed, as the store and the page's
/// socket tell once the server is dead.
#[derive(Clone, Copy, Debug)]
enum Landed {
    /// With nothing of the push's rewrite in the store: the record is the
    /// one from before the push and no file the rewrite made is left beside
    /// it. A kill between the rewrite's first step, which makes and removes
    /// an empty file there, and its next one counts here too.
    BeforeRewrite,
    /// While the new record was written: a file the rewrite made is left
    /// beside the record, and the record is the one from before the push.
    RecordWriting,
    /// Once the new record, holding the text with the push and naming a new
    /// journal id, had taken the record's name, and before the push's answer
    /// was sent.
    RecordPublished,
    /// Once the server had sent the push's answer.
    AfterAnswer,
}

/// How many rounds' kills landed where.
#[derive(Default)]
struct Landings {
    before: usize,
    writing: usize,
    published: usize,
    after: usize,
}

impl Landings {
    fn count(&mut self, landed: Landed) {
        match landed {
            Landed::BeforeRewrite => self.before += 1,
            Landed::RecordWriting => self.writing += 1,
            Landed::RecordPublished => self.published += 1,
            Landed::AfterAnswer => self.after += 1,
        }
    }

    /// The kills that landed while the record was being rewritten and the
    /// push was unanswered.
    fn in_window(&self) -> usize {
        self.writing + self.published
    }

    fn summary(&self, rounds: usize) -> String {
        format!(
            "of {rounds} rounds, {} killed before the rewrite, {} in the window ({} while the \
             new record was written, {} once it had taken the record's name), {} after the answer",
            self.before,
            self.in_window(),
            self.writing,
            self.published,
            self.after
        )
    }
}

/// What a rollover round expects the restarted server to serve.
#[derive(Clone, Copy)]
enum Expected {
    /// The text before the push, or it with the push.
    BeforeOrWith,
    /// Those texts short of their first character, an acknowledged one,
    /// which no server that keeps every acknowledged character serves: a
    /// control's.
    FirstCharacterDropped,
}

/// One rollover round: clear the text, fill the journal with awaited large
/// pushes, send the large push the journal cannot hold, which the server
/// takes by rewriting the record, and kill at `kill_at` while it is
/// unanswered. Then read where the kill landed, restart, and check the
/// served text, its conflict state, the store's set-aside files and the
/// restarted server's recovery warnings. `write_seen` is the time from the
/// send to the write's start that the last round saw; this round updates
/// it.
async fn rollover_round(
    run: &mut Run,
    client: &reqwest::Client,
    round: usize,
    kill_at: KillAt,
    write_seen: &mut Duration,
    expected: Expected,
) -> Landed {
    run.page.clear().await;
    for push in 0..FILL_PUSHES {
        let insert = large_insert(round, push, run.page.text.is_empty());
        run.page.append(&insert).await;
    }
    let dir = records_dir(run.store.as_deref().expect("the store is resolved"));
    let before = RecordLook::take(&dir);
    let journal_before = read_record(&dir).and_then(|(journal, _)| journal);
    let acknowledged = run.page.text.clone();
    let insert = large_insert(round, FILL_PUSHES, false);
    let with = format!("{acknowledged}{insert}");
    run.page.send(append_changes(&acknowledged, &insert)).await;
    let sent = Instant::now();
    let deadline = match kill_at {
        KillAt::Share(percent) => Some(sent + *write_seen * percent / 100),
        _ => None,
    };
    // Spin on the store and the socket, so that the kill follows what it
    // waits for by as little as a look takes.
    let mut began = None;
    let mut filling = None;
    let mut published = None;
    let mut seen = Vec::new();
    let mut answer = None;
    loop {
        if let Some(message) = run.page.socket.next().now_or_never() {
            match message {
                Some(Ok(Message::Text(text))) => {
                    let frame: Value =
                        serde_json::from_str(text.as_str()).expect("server frames are JSON");
                    if answers_the_push(&frame) {
                        answer = Some(frame);
                    }
                }
                Some(Ok(_)) => {}
                other => {
                    panic!("round {round}: the document socket ended before the kill: {other:?}")
                }
            }
        }
        let look = RecordLook::take(&dir);
        let at = sent.elapsed();
        if published.is_none() && look.stamp != before.stamp {
            published = Some(at);
        }
        if began.is_none() && (published.is_some() || look.new_beside(&before)) {
            began = Some(at);
            seen = look.new_names(&before);
        }
        if filling.is_none() && (published.is_some() || look.filling_since(&before, &dir)) {
            filling = Some(at);
        }
        let due = match kill_at {
            KillAt::WriteSeen => filling.is_some(),
            KillAt::RecordSeen => published.is_some(),
            KillAt::Share(_) => deadline.is_some_and(|deadline| Instant::now() >= deadline),
            KillAt::Answered => false,
        };
        if due || answer.is_some() {
            break;
        }
        assert!(
            at < FRAME_BOUND,
            "round {round}: the push past the journal's bound was neither answered nor seen in \
             the store within {FRAME_BOUND:?}"
        );
        tokio::task::yield_now().await;
    }
    let (killed_at, _) = run.kill_server().await;
    let killed = killed_at.duration_since(sent);
    if answer.is_none() {
        answer = answer_left_on(&mut run.page.socket).await;
    }
    let after = RecordLook::take(&dir);
    let left = after.new_names(&before);
    let record_after = read_record(&dir);
    let record_state = match &record_after {
        None => "no record".to_string(),
        Some((journal, _)) if after.stamp == before.stamp && *journal == journal_before => {
            "the record from before the push".to_string()
        }
        Some((journal, text)) if *journal != journal_before && *text == with => {
            "the push's record".to_string()
        }
        Some((journal, text)) => format!(
            "another record of {} bytes naming {} journal",
            text.len(),
            if *journal == journal_before {
                "the same"
            } else {
                "a new"
            }
        ),
    };
    let landed = match (&answer, record_after) {
        (Some(_), _) => Landed::AfterAnswer,
        (None, Some((journal, text))) if journal != journal_before && text == with => {
            Landed::RecordPublished
        }
        (None, _) if after.stamp == before.stamp && after.new_beside(&before) => {
            Landed::RecordWriting
        }
        _ => Landed::BeforeRewrite,
    };
    if let Some(began) = began {
        *write_seen = began;
    }

    let snapshot = run.restart(Some(round)).await;
    let served = served_text(&snapshot);
    let (text_before, text_with) = match expected {
        Expected::BeforeOrWith => (acknowledged, with),
        Expected::FirstCharacterDropped => {
            let short: String = acknowledged.chars().skip(1).collect();
            let short_with = format!("{short}{insert}");
            (short, short_with)
        }
    };
    let timing = format!(
        "{kill_at:?}, killed {killed:?} after the send (write seen begun at {began:?} as \
         {seen:?}, filling at {filling:?}, new record seen at {published:?}), left {left:?} \
         beside {record_state}, landed {landed:?}"
    );
    let served_as = if served == text_with {
        "with"
    } else if served == text_before {
        "without"
    } else {
        let message = format!(
            "round {round}: the served text is neither the text before the rollover push nor it \
             with the push, {timing}: {}",
            compare(&text_before, served)
        );
        run.fail(Some(round), message);
        "neither with nor without"
    };
    eprintln!("round {round}: served the text {served_as} the push, {timing}");
    if let Some(frame) = &answer {
        if frame["type"] != "push-ok" {
            let message =
                format!("round {round}: the rollover push was refused, {timing}: {frame}");
            run.fail(Some(round), message);
        } else if served != text_with {
            let message = format!(
                "round {round}: the rollover push was answered push-ok before the kill and the \
                 served text lacks it, {timing}: {}",
                compare(&text_with, served)
            );
            run.fail(Some(round), message);
        }
    }
    if snapshot["conflicted"] != false {
        let message = format!(
            "round {round}: the restarted server's snapshot is conflicted ({}), {timing}",
            snapshot["conflicted"]
        );
        run.fail(Some(round), message);
    }
    run.check_set_aside(round);
    let warnings = recovery_warnings(client, &run.live.endpoint).await;
    if !warnings.is_empty() {
        let message = format!(
            "round {round}: the restarted server warns of recovered text, {timing}: {warnings:?}"
        );
        run.fail(Some(round), message);
    }
    landed
}

/// Run `rounds` rollover rounds, the kill of each at `kill_at(round)`, each
/// expecting `expected`; count where the kills landed, and fail the run as
/// not proving if none landed while the record was being rewritten.
async fn rollover_run(rounds: usize, kill_at: impl Fn(usize) -> KillAt, expected: Expected) {
    let mut run = Run::start().await;
    // The store is read while no server runs, and the first round reads it
    // before its kill: the first server is killed and restarted first.
    run.kill_server().await;
    run.restart(None).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(FRAME_BOUND)
        .build()
        .expect("an HTTP client");
    let mut landings = Landings::default();
    let mut write_seen = FIRST_WRITE_GUESS;
    for round in 0..rounds {
        let landed = rollover_round(
            &mut run,
            &client,
            round,
            kill_at(round),
            &mut write_seen,
            expected,
        )
        .await;
        landings.count(landed);
    }
    run.end().await;
    let summary = landings.summary(rounds);
    eprintln!("rollover kills: {summary}");
    if landings.in_window() == 0 {
        run.fail(
            None,
            format!(
                "no kill landed while the record was being rewritten, so this run does not \
                 prove a kill there: {summary}"
            ),
        );
    }
    run.verdict(rounds);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kill_while_the_record_is_rewritten_serves_the_text_before_or_with_the_push() {
    let rounds = rounds(ROLLOVER_KILLS);
    bounded(
        rounds,
        rollover_run(rounds, rollover_kill, Expected::BeforeOrWith),
    )
    .await;
}

/// Shows that the rollover arm's text check fails for a text that lost an
/// acknowledged character: the expected texts lack the first character of
/// the text before the push.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a control of the rollover arm's text check; run it with --ignored"]
#[should_panic(expected = "is neither the text before the rollover push nor")]
async fn a_rollover_expectation_short_of_an_acknowledged_character_fails_the_text_check() {
    bounded(
        1,
        rollover_run(1, rollover_kill, Expected::FirstCharacterDropped),
    )
    .await;
}

/// Shows that a rollover run whose kills all follow the push's answer fails
/// as not proving a kill during the rewrite.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a control of the rollover arm's window count; run it with --ignored"]
#[should_panic(expected = "no kill landed while the record was being rewritten")]
async fn a_rollover_run_whose_kills_all_follow_the_answer_fails_as_not_proving() {
    bounded(
        2,
        rollover_run(2, |_| KillAt::Answered, Expected::BeforeOrWith),
    )
    .await;
}

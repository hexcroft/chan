//! The kill driver of the move tests, and its own tests.
//!
//! A test that wants a process dead at a named point of a move runs itself
//! again in a child process ([`kill`]). The child finds itself to be one
//! ([`child`]), opens the workspace it was given, arms its point
//! ([`Child::arm`]) and runs its scenario; where the point is reached it
//! says so on its standard output and waits there. The parent reads that
//! line, kills the child and waits for it, and then opens the workspace
//! twice more, one time after the other ([`restarts`]), to read what each
//! restart finds, the first with chosen steps failing once.
//!
//! A child never outlives its parent. The parent holds it in a guard that
//! kills it and waits for it on every way out, a panic included. A parked
//! child waits in a read of its standard input, whose other end the guard
//! holds and never writes to, so that read ends when the parent is gone by
//! any way, and the child then ends itself; a watchdog, started as soon as
//! a child knows itself to be one, ends a child that is stuck anywhere else
//! or whose standard input was no pipe.
//!
//! The parent reads two kinds of line, each whole and begun at the first
//! column: `reached <point> <n>`, which the child writes at its kill point,
//! and `dispatch <what>`, which says which way a child's move went and is
//! kept in the sequence it came ([`Killed::dispatch`]). Every other line of
//! the child's standard output, the test harness's own included, and every
//! line of its standard error, are kept for a failure's message and reach
//! no other reader: what a child's own failure prints is never read as the
//! parent test's.

use std::io::{self, BufRead as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::library::Library;
use crate::move_hooks::{self, Observing, Point};
use crate::sidecar_store::stages::Stage;
use crate::sidecar_store::Outcome;
use crate::{PrivateDebt, PrivateRole, Workspace};

const SCENARIO_ENV: &str = "CHAN_TEST_MOVE_KILL_SCENARIO";
const POINT_ENV: &str = "CHAN_TEST_MOVE_KILL_POINT";
const NTH_ENV: &str = "CHAN_TEST_MOVE_KILL_NTH";
const CONFIG_ENV: &str = "CHAN_TEST_MOVE_KILL_CONFIG";
const ROOT_ENV: &str = "CHAN_TEST_MOVE_KILL_ROOT";

/// The environment variable that picks one part of a kill test's rows,
/// read by [`rows`]: `<k>/<n>`.
pub(crate) const ROWS_ENV: &str = "CHAN_TEST_MOVE_ROWS";

/// How long [`kill`] waits for the child to reach its point.
const KILL_BOUND: Duration = Duration::from_secs(60);

/// How long the parent waits for a child that has ended to close its
/// output.
const DRAIN_BOUND: Duration = Duration::from_secs(30);

/// How long a child lives at most, from the moment it knows itself to be
/// one.
const WATCHDOG: Duration = Duration::from_secs(300);

/// The status of a parked child that found its parent gone.
const PARENT_GONE: i32 = 86;

/// The status of a child its watchdog ended.
const WATCHDOG_ENDED: i32 = 87;

/// Which root a point is reached under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    /// The workspace root.
    Tree,
    /// The root of the workspace's editor store, which holds the move
    /// records.
    Store,
}

impl Scope {
    /// The root of `workspace` this scope names, as the points reached
    /// under it name it.
    fn path(self, workspace: &Workspace) -> PathBuf {
        match self {
            Self::Tree => workspace.root().to_path_buf(),
            Self::Store => {
                let store = workspace.editor_sessions();
                store.expect("the editor store opens").root().to_path_buf()
            }
        }
    }

    fn word(self) -> &'static str {
        match self {
            Self::Tree => "tree",
            Self::Store => "store",
        }
    }
}

/// Where a child is killed: at the `nth` reach, counted from one, of
/// `point` under `scope`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct KillAt {
    pub(crate) scope: Scope,
    pub(crate) point: Point,
    pub(crate) nth: usize,
}

/// A child that was killed at its point.
#[derive(Debug)]
pub(crate) struct Killed {
    /// The class and the leg the child reported before its kill point, in
    /// the sequence it took them.
    pub(crate) dispatch: Vec<String>,
}

/// A child that was not killed at its point.
#[derive(Debug)]
pub(crate) struct KillFailure {
    /// What went wrong.
    pub(crate) reason: String,
    /// Every line of the child's standard output that was none of the
    /// driver's, and every line of its standard error after `stderr: `.
    pub(crate) output: String,
    /// Whether no child is left: it was waited for, or was never started.
    pub(crate) reaped: bool,
    /// The process id of the child, read from the handle that started it;
    /// `None` where none was started.
    pub(crate) pid: Option<u32>,
}

/// The name the test harness runs the test `name` of the module `module`
/// by: `module_path!()` without the crate's name, then the test's.
pub(crate) fn test_path(module: &str, name: &str) -> String {
    match module.split_once("::") {
        Some((_, inner)) => format!("{inner}::{name}"),
        None => name.to_string(),
    }
}

/// A test running as the child of a kill.
pub(crate) struct Child {
    scenario: String,
    scope: Scope,
    /// The point to wait at, as `Debug` spells it.
    point: String,
    nth: usize,
    config: PathBuf,
    root: PathBuf,
}

/// The child this process is, or `None` in a process no kill started. A
/// child ends itself, with status 87, 300 seconds after this call, whatever
/// it is doing by then: one that is stuck before or after it is armed
/// cannot outlive a parent that is gone.
pub(crate) fn child() -> Option<Child> {
    let scenario = std::env::var(SCENARIO_ENV).ok()?;
    std::thread::spawn(|| {
        std::thread::sleep(WATCHDOG);
        std::process::exit(WATCHDOG_ENDED);
    });
    let var = |name: &str| {
        let value = std::env::var_os(name);
        value.unwrap_or_else(|| panic!("a kill's child was started without {name}"))
    };
    let at = var(POINT_ENV).into_string().expect("a point is text");
    let (scope, point) = at.split_once(' ').expect("a scope, a space and a point");
    let scope = match scope {
        "tree" => Scope::Tree,
        "store" => Scope::Store,
        other => panic!("{POINT_ENV} names the scope {other:?}"),
    };
    let nth = var(NTH_ENV).into_string().expect("a count is text");
    Some(Child {
        scenario,
        scope,
        point: point.to_string(),
        nth: nth.parse().expect("a count is a number"),
        config: PathBuf::from(var(CONFIG_ENV)),
        root: PathBuf::from(var(ROOT_ENV)),
    })
}

impl Child {
    /// Which of its test's scenarios the child runs.
    pub(crate) fn scenario(&self) -> &str {
        &self.scenario
    }

    /// The library's configuration file.
    pub(crate) fn config(&self) -> &Path {
        &self.config
    }

    /// The workspace root.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Arm the child's kill point for `workspace`, until the guard drops:
    /// the thread that reaches it for the nth time says so on standard
    /// output and never goes on. It waits for the parent to kill the
    /// process, and ends the process itself, with status 86, when the
    /// parent is gone instead.
    pub(crate) fn arm(&self, workspace: &Workspace) -> Observing {
        let scope = self.scope.path(workspace);
        let (point, nth) = (self.point.clone(), self.nth);
        let reaches = AtomicUsize::new(0);
        move_hooks::observe(move |reached| {
            if reached.scope != scope || format!("{:?}", reached.point) != point {
                return Ok(());
            }
            if reaches.fetch_add(1, Ordering::SeqCst) + 1 != nth {
                return Ok(());
            }
            say(&format!("reached {point} {nth}"));
            park()
        })
    }
}

/// Write `line` to the real standard output as a line of its own, and
/// flush it. The harness leaves the test's name on an unfinished line
/// while a test runs alone, so the line is begun afresh first.
fn say(line: &str) {
    let mut out = io::stdout().lock();
    // A parent that is gone reads nothing, and the wait that follows a
    // line ends at once then.
    let _ = write!(out, "\n{line}\n").and_then(|()| out.flush());
}

/// Wait until the parent closes its end of this process's standard input,
/// which it does only by ending, and end this process then.
fn park() -> ! {
    let mut stdin = io::stdin().lock();
    let mut byte = [0u8; 1];
    loop {
        match stdin.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    std::process::exit(PARENT_GONE)
}

/// A child process, with the parent's end of its standard input. Dropping
/// it kills the child, where it still runs, and waits for it.
struct Reaper {
    child: std::process::Child,
    status: Option<ExitStatus>,
}

impl Reaper {
    /// Kill the child and wait for it, once: its status.
    fn end(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        // A child that has ended refuses the kill; the wait answers for
        // both, and closes the child's standard input before it waits.
        let _ = self.child.kill();
        let status = self.child.wait()?;
        self.status = Some(status);
        Ok(status)
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

thread_local! {
    /// How many children the driver has started on this thread.
    static SPAWNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many children the driver has started on the calling thread, which
/// is one test's own: the difference of two readings is what a test
/// started between them.
pub(crate) fn spawned() -> usize {
    SPAWNED.with(std::cell::Cell::get)
}

/// A started child and what it has said so far.
struct Running {
    reaper: Reaper,
    lines: Receiver<String>,
    readers: Vec<JoinHandle<()>>,
    output: String,
    dispatch: Vec<String>,
}

/// Send each line read from `from` over `to`, `prefix` before it, until the
/// other end of `from` closes or nobody listens.
fn forward(
    from: impl io::Read + Send + 'static,
    prefix: &'static str,
    to: mpsc::Sender<String>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut from = io::BufReader::new(from);
        let mut line = Vec::new();
        while matches!(from.read_until(b'\n', &mut line), Ok(read) if read > 0) {
            let text = String::from_utf8_lossy(&line);
            if to.send(format!("{prefix}{}", text.trim_end())).is_err() {
                break;
            }
            line.clear();
        }
    })
}

/// Run the test `test` again as the child of a kill at `at`, with its
/// standard input, output and error piped.
fn start(
    test: &str,
    scenario: &str,
    at: &KillAt,
    config: &Path,
    root: &Path,
) -> io::Result<Running> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(SCENARIO_ENV, scenario)
        .env(POINT_ENV, format!("{} {:?}", at.scope.word(), at.point))
        .env(NTH_ENV, at.nth.to_string())
        .env(CONFIG_ENV, config)
        .env(ROOT_ENV, root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut reaper = Reaper {
        child: command.spawn()?,
        status: None,
    };
    SPAWNED.with(|spawned| spawned.set(spawned.get() + 1));
    let unpiped = || io::Error::other("the child's output is not piped");
    let stdout = reaper.child.stdout.take().ok_or_else(unpiped)?;
    let stderr = reaper.child.stderr.take().ok_or_else(unpiped)?;
    let (sent, lines) = mpsc::channel();
    // A line of the child's standard error is never one of the driver's.
    let readers = vec![
        forward(stdout, "", sent.clone()),
        forward(stderr, "stderr: ", sent),
    ];
    Ok(Running {
        reaper,
        lines,
        readers,
        output: String::new(),
        dispatch: Vec::new(),
    })
}

impl Running {
    /// Keep a line that is not the kill point's.
    fn keep(&mut self, line: String) {
        match line.strip_prefix("dispatch ") {
            Some(taken) => self.dispatch.push(taken.to_string()),
            None => {
                self.output.push_str(&line);
                self.output.push('\n');
            }
        }
    }

    /// Read the child's lines until the one that says it reached `at`,
    /// for at most `bound`: `Err` says why that line did not come.
    fn await_point(&mut self, at: &KillAt, bound: Duration) -> Result<(), String> {
        let expected = format!("reached {:?} {}", at.point, at.nth);
        let deadline = Instant::now() + bound;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) if line == expected => return Ok(()),
                Ok(line) if line.starts_with("reached ") => {
                    return Err(format!("the child said `{line}`, not `{expected}`"))
                }
                Ok(line) => self.keep(line),
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "the child did not say `{expected}` within {bound:?}"
                    ))
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(format!("the child ended before it said `{expected}`"))
                }
            }
        }
    }

    /// Read what is left of the output of a child that has ended, until
    /// its pipes close, for at most [`DRAIN_BOUND`]; whether they closed.
    fn drain(&mut self) -> bool {
        let deadline = Instant::now() + DRAIN_BOUND;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => self.keep(line),
                Err(RecvTimeoutError::Timeout) => return false,
                Err(RecvTimeoutError::Disconnected) => {
                    // Both readers have sent their last line and are ending.
                    for reader in self.readers.drain(..) {
                        let _ = reader.join();
                    }
                    return true;
                }
            }
        }
    }
}

/// Run the test `test` again in a child process as its scenario
/// `scenario`, on the library whose configuration file is `config` and the
/// workspace root `root`, and kill the child once it says it reached `at`,
/// waiting at most `bound` for that. The child is killed and waited for
/// whatever happens, and its output read to the end.
///
/// `Err` where the child ended before it reached the point, said it
/// reached another, did not say so within `bound`, could not be started or
/// waited for, or (on Unix) did not die by the kill.
pub(crate) fn try_kill(
    test: &str,
    scenario: &str,
    at: &KillAt,
    config: &Path,
    root: &Path,
    bound: Duration,
) -> std::result::Result<Killed, KillFailure> {
    let mut running = match start(test, scenario, at, config, root) {
        Ok(running) => running,
        Err(error) => {
            return Err(KillFailure {
                reason: format!("the child could not be started: {error}"),
                output: String::new(),
                reaped: true,
                pid: None,
            })
        }
    };
    let pid = running.reaper.child.id();
    let reached = running.await_point(at, bound);
    let ended = running.reaper.end();
    let closed = ended.is_ok() && running.drain();
    let verdict = match (reached, &ended) {
        (Err(reason), _) => Err(reason),
        (Ok(()), Err(error)) => Err(format!("the child could not be waited for: {error}")),
        (Ok(()), Ok(_)) if !closed => Err(format!(
            "the killed child's output did not end within {DRAIN_BOUND:?}"
        )),
        (Ok(()), Ok(status)) => died_by_kill(*status),
    };
    match verdict {
        Ok(()) => Ok(Killed {
            dispatch: running.dispatch,
        }),
        Err(reason) => Err(KillFailure {
            reason,
            output: running.output,
            reaped: ended.is_ok(),
            pid: Some(pid),
        }),
    }
}

/// Whether a child that was parked at its point ended by the parent's
/// kill and by nothing of its own.
#[cfg(unix)]
fn died_by_kill(status: ExitStatus) -> Result<(), String> {
    use std::os::unix::process::ExitStatusExt as _;
    if status.signal() == Some(libc::SIGKILL) {
        Ok(())
    } else {
        Err(format!("the parked child did not die by SIGKILL: {status}"))
    }
}

/// Off Unix a killed process has no signal to read: any end counts.
#[cfg(not(unix))]
fn died_by_kill(status: ExitStatus) -> Result<(), String> {
    let _ = status;
    Ok(())
}

/// [`try_kill`] with a bound of 60 seconds, a failure failing the test.
pub(crate) fn kill(test: &str, scenario: &str, at: &KillAt, config: &Path, root: &Path) -> Killed {
    let killed = try_kill(test, scenario, at, config, root, KILL_BOUND);
    assert!(
        killed.is_ok(),
        "the {scenario} child of {test} was not killed at {at:?}: {killed:?}"
    );
    killed.expect("a kill, asserted above")
}

/// One step of the first restart that fails once: the first reach of
/// `point` under `scope` whose item is `item` or lies under it.
pub(crate) struct Fail {
    pub(crate) scope: Scope,
    pub(crate) item: String,
    pub(crate) point: Point,
}

impl Fail {
    /// The barrier of the move records in the store's directory `dir`
    /// (`moves` or `moves-held`): its sync of that directory.
    pub(crate) fn barrier(dir: &str) -> Self {
        Self {
            scope: Scope::Store,
            item: dir.to_string(),
            point: Point::Store(Stage::ProveDirSync),
        }
    }
}

/// Open the library at `config` and the workspace at `root` twice, one
/// time after the other, as two restarts after a kill, and answer what
/// `pass` answers for each. `pass` is given the workspace, its startup
/// recovery stopped, and which restart it is, 0 and then 1; everything is
/// closed before the second restart opens. During the first restart each
/// of `fails_once` fails once.
pub(crate) fn restarts<T>(
    config: &Path,
    root: &Path,
    fails_once: &[Fail],
    mut pass: impl FnMut(&Arc<Workspace>, usize) -> T,
) -> [T; 2] {
    let mut restart = |nth: usize| {
        let library = Library::open_at(config.to_path_buf()).expect("the library opens again");
        let workspace = library
            .open_workspace(root)
            .expect("the workspace opens again");
        workspace.stop_open_recovery();
        let armed = fails_once.iter().filter(|_| nth == 0);
        let _failing: Vec<Observing> = armed
            .map(|fail| {
                let scope = fail.scope.path(&workspace);
                move_hooks::fail_at(&scope, &fail.item, fail.point, 1)
            })
            .collect();
        pass(&workspace, nth)
    };
    [restart(0), restart(1)]
}

/// Which of a kill test's `count` rows this run takes, by index: every
/// row where [`ROWS_ENV`] is unset, and where it is `<k>/<n>` the rows
/// whose index leaves `k` when divided by `n`, so that `n` runs, one for
/// each `k`, take every row once.
pub(crate) fn rows(count: usize) -> Vec<usize> {
    rows_of(count, part())
}

/// How many of a kill test's `count` rows this run takes, by arithmetic on
/// what [`ROWS_ENV`] names and with no row listed: the number a test
/// compares the children it started with ([`spawned`]), so that a row left
/// out, or run twice, shows.
pub(crate) fn row_count(count: usize) -> usize {
    count_of(count, part())
}

/// The part of its rows a run takes, as [`ROWS_ENV`] names it: `None`
/// where it is unset, and `(k, n)` for `<k>/<n>`.
fn part() -> Option<(usize, usize)> {
    match std::env::var(ROWS_ENV) {
        Ok(part) => Some(parsed(&part)),
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => panic!("{ROWS_ENV} cannot be read: {error}"),
    }
}

/// The `(k, n)` that `<k>/<n>` spells, `k` below `n`.
fn parsed(part: &str) -> (usize, usize) {
    let numbers = part
        .split_once('/')
        .and_then(|(k, n)| Some((k.parse::<usize>().ok()?, n.parse::<usize>().ok()?)));
    let Some(numbers) = numbers.filter(|(k, n)| k < n) else {
        panic!("{ROWS_ENV} is {part:?}: it is <k>/<n> with k below n");
    };
    numbers
}

/// [`rows`] for the part `part`.
fn rows_of(count: usize, part: Option<(usize, usize)>) -> Vec<usize> {
    match part {
        None => (0..count).collect(),
        Some((k, n)) => (0..count).filter(|row| row % n == k).collect(),
    }
}

/// [`row_count`] for the part `part`.
fn count_of(count: usize, part: Option<(usize, usize)>) -> usize {
    match part {
        None => count,
        // The indices k, k + n, k + 2n and so on that are below `count`.
        Some((k, n)) => count.saturating_sub(k).div_ceil(n),
    }
}

// ---- the driver's own tests

/// An open record of one file's move on ext4, as the store's golden one
/// spells it.
const OPEN: &str = r#"{"format":1,"intent_id":"000102030405060708090a0b0c0d0e0f","order":"13","src":"notes/a.md","dst":"archive/a.md","kind":"file","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131073","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"131080"},"dst":{"dev":"2049","id":"131090"}},"case_only":false,"private_leaf":".chan-write-new-1f-0000000000000007","probe_leaf":".chan-write-new-1f-0000000000000008","placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":null}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"dirty","dev":"2049","id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"}],"files":[],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"44c85bc0673f014c5b897c3da6bd9d0202c67305ce16996fa5f98aa0911bb4c3"}"#;

const OPEN_ID: &str = "000102030405060708090a0b0c0d0e0f";

/// A registered workspace, closed, whose editor store holds the open
/// record alone, as a process that began a move and went left it.
struct Seeded {
    config: PathBuf,
    /// The editor store's directory.
    store: PathBuf,
    root: tempfile::TempDir,
    _home: tempfile::TempDir,
}

fn seeded() -> Seeded {
    let (home, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let config = home.path().join("config.toml");
    let library = Library::open_at(config.clone()).unwrap();
    library.register_workspace(root.path()).unwrap();
    let workspace = library.open_workspace(root.path()).unwrap();
    workspace.stop_open_recovery();
    let store = workspace.editor_sessions().unwrap().root().to_path_buf();
    std::fs::create_dir_all(store.join("moves")).unwrap();
    std::fs::write(store.join(format!("moves/{OPEN_ID}.json")), OPEN).unwrap();
    Seeded {
        config,
        store,
        root,
        _home: home,
    }
}

/// The names in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// The private name the held envelope of these tests records.
fn debt() -> PrivateDebt {
    let name = "notes/.chan-write-new-1f-0000000000000007";
    PrivateDebt::unproved(name.to_string(), PrivateRole::PrivateLeaf)
}

/// What the child of either test below does: it opens the workspace it was
/// given, arms its kill point and writes the held envelope of the open
/// record its store holds. The `missed` child's point is never reached, so
/// it then stays, as a parked child does; any other child was to be killed
/// inside that write.
fn run_child(child: &Child) -> ! {
    let library = Library::open_at(child.config().to_path_buf()).unwrap();
    let workspace = library.open_workspace(child.root()).unwrap();
    workspace.stop_open_recovery();
    let _armed = child.arm(&workspace);
    let store = workspace.move_store().unwrap();
    let open = store.open_intents().unwrap().intents.pop();
    let open = open.expect("the store holds the open record");
    let held = store.hold(&open, &[], &[debt()]);
    match child.scenario() {
        "missed" => park(),
        scenario => panic!("the {scenario} child ran past its kill point: {held:?}"),
    }
}

/// A child killed just before a held envelope takes its name leaves the
/// whole record in its temporary and no envelope. The first restart writes
/// the envelope and, with the barrier of its directory failing once, does
/// not answer it as held; the second finds it written, proves it and
/// answers it. The temporary the kill left is read by neither and stays.
#[test]
fn a_killed_child_is_restarted_twice() {
    let test = test_path(module_path!(), "a_killed_child_is_restarted_twice");
    if let Some(child) = child() {
        run_child(&child);
    }

    let cuts = [KillAt {
        scope: Scope::Store,
        point: Point::Store(Stage::NewPublish),
        nth: 1,
    }];
    let before = spawned();
    for row in rows(cuts.len()) {
        let started = Instant::now();
        let seeded = seeded();
        let killed = kill(
            &test,
            "hold",
            &cuts[row],
            &seeded.config,
            seeded.root.path(),
        );
        assert_eq!(killed.dispatch, [""; 0], "no move ran in the child");

        let held_dir = seeded.store.join("moves-held");
        let left = names(&held_dir);
        assert_eq!(left.len(), 1, "the record's temporary alone: {left:?}");
        assert!(crate::fs_ops::is_made_temp_name(&left[0]), "{left:?}");
        let staged = std::fs::read(held_dir.join(&left[0])).unwrap();

        let fails = [Fail::barrier("moves-held")];
        let found = restarts(
            &seeded.config,
            seeded.root.path(),
            &fails,
            |workspace, _| {
                let store = workspace.move_store().unwrap();
                let open = store.open_intents().unwrap().intents.pop();
                let written = store.hold(&open.expect("the open record"), &[], &[debt()]);
                let found = store.open_intents().unwrap();
                let ids = |intents: &[crate::MoveIntent]| -> Vec<String> {
                    let ids = intents.iter().map(|intent| intent.intent_id().to_string());
                    ids.collect()
                };
                (
                    matches!(written, Outcome::Done(_)),
                    ids(&found.intents),
                    found.held.len(),
                    ids(&found.uncertain),
                    found.unproved,
                )
            },
        );
        let id = || vec![OPEN_ID.to_string()];
        assert_eq!(
            found[0],
            (true, id(), 0, id(), vec![]),
            "the first restart writes the envelope and does not prove it"
        );
        assert_eq!(
            found[1],
            (true, id(), 1, vec![], vec![]),
            "the second restart finds the envelope and proves it"
        );

        let envelope = format!("{OPEN_ID}.json");
        let mut expected = [envelope.clone(), left[0].clone()];
        expected.sort();
        assert_eq!(names(&held_dir), expected, "the temporary is still there");
        assert_eq!(
            std::fs::read(held_dir.join(&envelope)).unwrap(),
            staged,
            "the temporary the kill left holds the whole record"
        );
        assert_eq!(std::fs::read(held_dir.join(&left[0])).unwrap(), staged);

        // The figure a matrix of kills is budgeted from.
        let _ = writeln!(
            io::stderr().lock(),
            "one kill cycle (fixture, child, kill, two restarts): {:?}",
            started.elapsed()
        );
    }
    assert_eq!(
        spawned() - before,
        row_count(cuts.len()),
        "one child for each row this run takes"
    );
}

/// A child that does not reach its point within the bound is killed, waited
/// for and reported with its output, and no process is left of it. A child
/// parked at its point whose parent goes without killing it, which the
/// closing of its standard input stands for, ends by itself.
#[test]
fn a_child_that_misses_its_point_is_killed_and_reported() {
    let test = test_path(
        module_path!(),
        "a_child_that_misses_its_point_is_killed_and_reported",
    );
    if let Some(child) = child() {
        run_child(&child);
    }

    let seeded = seeded();
    let never = KillAt {
        scope: Scope::Tree,
        point: Point::DomainRead,
        nth: 1,
    };
    let bound = Duration::from_secs(2);
    let started = Instant::now();
    let missed = try_kill(
        &test,
        "missed",
        &never,
        &seeded.config,
        seeded.root.path(),
        bound,
    );
    let waited = started.elapsed();
    assert!(missed.is_err(), "the point is never reached: {missed:?}");
    let failure = missed.expect_err("a failure, asserted above");
    assert!(failure.reaped, "{failure:?}");
    assert!(
        failure
            .reason
            .contains("did not say `reached DomainRead 1` within"),
        "{failure:?}"
    );
    assert!(
        waited >= bound && waited < bound + DRAIN_BOUND,
        "the bound was waited and no more than the child's end: {waited:?}"
    );
    let reached = |line: &str| line.starts_with("reached ");
    assert!(
        !failure.output.lines().any(reached),
        "whatever the child had printed by then names no point: {failure:?}"
    );
    assert!(failure.pid.is_some(), "a child was started: {failure:?}");
    let pid = failure.pid.expect("a child's id, asserted above");
    assert_eq!(
        crate::lock::process_alive(pid),
        crate::lock::ProcessLiveness::Dead,
        "no process {pid} is left"
    );

    // A store of its own: the child above may have written its envelope.
    let seeded = self::seeded();
    let at = KillAt {
        scope: Scope::Store,
        point: Point::Store(Stage::NewPublish),
        nth: 1,
    };
    let mut parked = start(&test, "hold", &at, &seeded.config, seeded.root.path()).unwrap();
    let reached = parked.await_point(&at, KILL_BOUND);
    assert_eq!(reached, Ok(()), "{}", parked.output);
    assert!(
        parked.output.contains("running 1 test"),
        "the harness's own lines are kept, and are none of the driver's: {}",
        parked.output
    );
    // The parent's end of the child's standard input closes, and nothing
    // kills the child.
    drop(parked.reaper.child.stdin.take());
    assert!(
        parked.drain(),
        "the child ends by itself within {DRAIN_BOUND:?}: {}",
        parked.output
    );
    let status = parked.reaper.child.wait().unwrap();
    assert_eq!(status.code(), Some(PARENT_GONE), "{status}");
}

/// With no part named every row is taken; with one named, the rows of that
/// part, and the parts together take every row once. The count of a part,
/// made by arithmetic, is the number of rows the part lists.
#[test]
fn a_named_part_takes_its_share_of_the_rows() {
    assert_eq!(rows_of(5, None), [0, 1, 2, 3, 4]);
    assert_eq!(rows_of(5, Some(parsed("0/2"))), [0, 2, 4]);
    assert_eq!(rows_of(5, Some(parsed("1/2"))), [1, 3]);
    assert_eq!(rows_of(1, Some(parsed("1/2"))), [0usize; 0]);
    let mut all: Vec<usize> = (0..3).flat_map(|k| rows_of(7, Some((k, 3)))).collect();
    all.sort_unstable();
    assert_eq!(all, [0, 1, 2, 3, 4, 5, 6]);

    for count in 0..10 {
        assert_eq!(count_of(count, None), count);
        for n in 1..5 {
            for k in 0..n {
                let part = Some((k, n));
                let listed = rows_of(count, part).len();
                assert_eq!(count_of(count, part), listed, "{count} rows, {k}/{n}");
            }
        }
    }
}

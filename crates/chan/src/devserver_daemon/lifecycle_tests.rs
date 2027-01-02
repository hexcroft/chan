use super::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

type SignalHook = Box<dyn FnMut(u32)>;
type SignalKindHook = Box<dyn FnMut(u32, bool)>;
type GracefulShutdownHook = Box<dyn FnMut(u32, SocketAddr) -> bool>;
type ShutdownOutcomeHook =
    Box<dyn FnMut(u32, SocketAddr) -> crate::devserver::management::ShutdownRequestOutcome>;

thread_local! {
    static SPAWN: RefCell<Option<Result<Child>>> = const { RefCell::new(None) };
    static SPAWN_RESTART: RefCell<Option<Result<Child>>> = const { RefCell::new(None) };
    static GRACEFUL_SHUTDOWN: RefCell<Option<GracefulShutdownHook>> = const { RefCell::new(None) };
    static SHUTDOWN_OUTCOME: RefCell<Option<ShutdownOutcomeHook>> = const { RefCell::new(None) };
    static SIGNAL: RefCell<Option<SignalHook>> = const { RefCell::new(None) };
    static SIGNAL_KIND: RefCell<Option<SignalKindHook>> = const { RefCell::new(None) };
    static WAIT: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
    static TIMEOUT: Cell<Option<Duration>> = const { Cell::new(None) };
    static GRACEFUL_TIMEOUT: Cell<Option<Duration>> = const { Cell::new(None) };
    static SIGNAL_GRACE: Cell<Option<Duration>> = const { Cell::new(None) };
}

const SPAWN_REACHED: &str = "test-only daemon spawn boundary reached";
const RESTART_SPAWN_REACHED: &str = "test-only restart helper spawn boundary reached";
const START_REFUSAL: &str = "chan devserver: a self-managed daemon is starting but has not written its pidfile yet. Retry shortly, or use --force if it is wedged.";

struct Hooks;

impl Hooks {
    fn new() -> Self {
        SPAWN.with(|hook| *hook.borrow_mut() = Some(Err(anyhow::anyhow!(SPAWN_REACHED))));
        SPAWN_RESTART
            .with(|hook| *hook.borrow_mut() = Some(Err(anyhow::anyhow!(RESTART_SPAWN_REACHED))));
        // Default to declining graceful HTTP shutdown in offline unit tests so
        // signal-path tests stay deterministic and never dial loopback.
        GRACEFUL_SHUTDOWN.with(|hook| *hook.borrow_mut() = Some(Box::new(|_, _| false)));
        // A missing signal expectation must never terminate the test process.
        SIGNAL.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|pid| panic!("unexpected signal to {pid}")))
        });
        Self
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        SPAWN.with(|hook| hook.borrow_mut().take());
        SPAWN_RESTART.with(|hook| hook.borrow_mut().take());
        GRACEFUL_SHUTDOWN.with(|hook| hook.borrow_mut().take());
        SHUTDOWN_OUTCOME.with(|hook| hook.borrow_mut().take());
        SIGNAL.with(|hook| hook.borrow_mut().take());
        SIGNAL_KIND.with(|hook| hook.borrow_mut().take());
        WAIT.with(|hook| hook.borrow_mut().take());
        TIMEOUT.with(|hook| hook.set(None));
        GRACEFUL_TIMEOUT.with(|hook| hook.set(None));
        SIGNAL_GRACE.with(|hook| hook.set(None));
    }
}

pub(super) fn spawn() -> Option<Result<Child>> {
    SPAWN.with(|hook| hook.borrow_mut().take())
}

pub(super) fn spawn_restart() -> Option<Result<Child>> {
    SPAWN_RESTART.with(|hook| hook.borrow_mut().take())
}

pub(super) fn graceful_shutdown_outcome(
    pid: u32,
    addr: SocketAddr,
) -> Option<crate::devserver::management::ShutdownRequestOutcome> {
    let explicit = SHUTDOWN_OUTCOME.with(|hook| hook.borrow_mut().as_mut().map(|cb| cb(pid, addr)));
    if explicit.is_some() {
        return explicit;
    }
    GRACEFUL_SHUTDOWN.with(|hook| {
        hook.borrow_mut().as_mut().map(|cb| {
            if cb(pid, addr) {
                crate::devserver::management::ShutdownRequestOutcome::Accepted
            } else {
                crate::devserver::management::ShutdownRequestOutcome::Failed("test declined".into())
            }
        })
    })
}

pub(super) fn signal_with_kind(pid: u32, force_kill: bool) -> bool {
    let handled = SIGNAL_KIND.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(pid, force_kill);
            true
        } else {
            false
        }
    });
    if handled {
        return true;
    }
    SIGNAL.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(pid);
            true
        } else {
            false
        }
    })
}

pub(super) fn wait() -> bool {
    WAIT.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook();
            true
        } else {
            false
        }
    })
}

pub(super) fn timeout(default: Duration) -> Duration {
    TIMEOUT.with(|hook| hook.get().unwrap_or(default))
}

pub(super) fn graceful_timeout(default: Duration) -> Duration {
    GRACEFUL_TIMEOUT.with(|hook| hook.get().unwrap_or(default))
}

pub(super) fn signal_grace(default: Duration) -> Duration {
    SIGNAL_GRACE.with(|hook| hook.get().unwrap_or(default))
}

fn held(addr: &str) -> DaemonLock {
    match DaemonLock::acquire(&daemon_lock_path(), &daemon_record_path(), addr, false).unwrap() {
        DaemonAcquire::Daemon(guard) => guard,
        DaemonAcquire::Running(_) => panic!("fixture: private daemon lock already held"),
    }
}

fn assert_spawn_untouched() {
    assert!(
        SPAWN.with(|hook| hook.borrow().is_some()),
        "spawn interception consumed"
    );
}

fn unknown_holder_message() -> String {
    let path = daemon_lock_path();
    format!("chan devserver: the daemon lock {} is held by a process that wrote no pidfile and did not release it within 15s; stop that process (on Linux, fuser {} names it) and retry.", path.display(), path.display())
}

// The spawn interception is thread-local: polling on a different runtime
// thread would bypass it and launch the test executable as a daemon.
#[tokio::test(flavor = "current_thread")]
async fn start_proceeds_after_unrecorded_lock_is_released() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let holder = held("127.0.0.1:8787");
    std::fs::remove_file(daemon_record_path()).unwrap();
    assert!(daemon_lock_held(&daemon_lock_path()));
    let mut start = Box::pin(start_devserver_chan(
        HomeWriterGuard::acquire_shared().unwrap(),
        "127.0.0.1:8787".parse().unwrap(),
        false,
        false,
        None,
    ));
    assert!(
        futures::poll!(start.as_mut()).is_pending(),
        "start did not wait for held lock"
    );
    drop(holder);
    assert!(!daemon_lock_held(&daemon_lock_path()));
    assert_eq!(start.await.unwrap_err().to_string(), SPAWN_REACHED);
}

fn known_stop_fixture() -> (Rc<Cell<usize>>, Rc<RefCell<Vec<u32>>>) {
    let holder = held("127.0.0.1:8787");
    let signals = Rc::new(RefCell::new(Vec::new()));
    let recorded = signals.clone();
    SIGNAL.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |pid| {
            recorded.borrow_mut().push(pid);
            std::fs::remove_file(daemon_record_path()).unwrap();
            assert!(daemon_lock_held(&daemon_lock_path()));
        }))
    });
    let waits = Rc::new(Cell::new(0));
    let observed = waits.clone();
    let mut holder = Some(holder);
    WAIT.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            observed.set(observed.get() + 1);
            assert!(read_daemon_record(&daemon_record_path()).is_none());
            assert!(
                daemon_lock_held(&daemon_lock_path()),
                "stop returned before release"
            );
            // Keep the holder through another probe: a record-only check at
            // the top of the next turn must not complete shutdown either.
            assert!(observed.get() <= 2);
            if observed.get() == 2 {
                drop(holder.take().expect("second wait releases the holder"));
            }
        }))
    });
    (waits, signals)
}

#[tokio::test(flavor = "current_thread")]
async fn inspection_and_stop_preserve_stale_records_in_an_incompatible_home() {
    let env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let dir = env.home().join("devserver");
    std::fs::create_dir_all(&dir).unwrap();
    let record = br#"{"pid":999999999,"creation_time":0,"addr":"127.0.0.1:8787","started_at":"2026-01-01T00:00:00Z"}"#;
    std::fs::write(daemon_record_path(), record).unwrap();
    assert!(read_daemon_record(&daemon_record_path()).is_some());
    let anchor = dir.join("instance.lock");
    for exclusive in [false, true] {
        let marker = dir.join("writer-version.json");
        let _owner = if exclusive {
            std::fs::remove_file(marker).unwrap();
            let file = File::create(&anchor).unwrap();
            file.try_lock().unwrap();
            Some(file)
        } else {
            std::fs::write(marker, br#"{"schema":1,"min_writer_version":2}"#).unwrap();
            None
        };
        status_devserver_chan(false, false).unwrap();
        stop_devserver_chan(false).await.unwrap();
        assert_eq!(std::fs::read(daemon_record_path()).unwrap(), record);
        assert_eq!(anchor.exists(), exclusive);
        assert!(!daemon_lock_path().exists());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn stop_live_daemon_waits_after_signalled_record_disappears() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let (waits, signals) = known_stop_fixture();
    stop_live_daemon(&daemon_lock_path(), &daemon_record_path(), STOP_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(
        waits.get(),
        2,
        "stop returned before the held-lock wait point"
    );
    assert_eq!(*signals.borrow(), [std::process::id()]);
    assert!(!daemon_lock_held(&daemon_lock_path()));
}

#[tokio::test(flavor = "current_thread")]
async fn stop_command_waits_after_signalled_record_disappears() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let (waits, signals) = known_stop_fixture();
    std::fs::write(
        _env.home().join("devserver/writer-version.json"),
        br#"{"schema":1,"min_writer_version":2}"#,
    )
    .unwrap();
    stop_devserver_chan(false).await.unwrap();
    assert_eq!(
        waits.get(),
        2,
        "stop returned before the held-lock wait point"
    );
    assert_eq!(*signals.borrow(), [std::process::id()]);
    assert!(!daemon_lock_held(&daemon_lock_path()));
}

#[tokio::test(flavor = "current_thread")]
async fn stop_signals_a_record_published_during_its_wait_once() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let holder = held("127.0.0.1:8787");
    let record = std::fs::read(daemon_record_path()).unwrap();
    std::fs::remove_file(daemon_record_path()).unwrap();
    let signals = Rc::new(RefCell::new(Vec::new()));
    let recorded = signals.clone();
    SIGNAL.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |pid| recorded.borrow_mut().push(pid)))
    });
    let waits = Rc::new(Cell::new(0));
    let observed = waits.clone();
    let recorded = signals.clone();
    let mut holder = Some(holder);
    WAIT.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            let turn = observed.get();
            observed.set(turn + 1);
            assert!(daemon_lock_held(&daemon_lock_path()));
            if turn == 0 {
                assert!(recorded.borrow().is_empty());
                std::fs::write(daemon_record_path(), &record).unwrap();
            } else {
                assert_eq!(
                    *recorded.borrow(),
                    [std::process::id()],
                    "appearing record must be signalled exactly once"
                );
                if turn == 2 {
                    drop(holder.take().unwrap());
                }
                assert!(turn <= 2);
            }
        }))
    });
    stop_live_daemon(&daemon_lock_path(), &daemon_record_path(), STOP_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(
        waits.get(),
        3,
        "stop returned without waiting for the holder"
    );
    assert_eq!(*signals.borrow(), [std::process::id()]);
    assert!(!daemon_lock_held(&daemon_lock_path()));
}

#[tokio::test(flavor = "current_thread")]
async fn stop_prefers_graceful_shutdown_without_signalling() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let holder = held("127.0.0.1:8787");
    let mut holder = Some(holder);
    let graceful = Rc::new(RefCell::new(Vec::new()));
    let recorded = graceful.clone();
    GRACEFUL_SHUTDOWN.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |pid, addr| {
            recorded.borrow_mut().push((pid, addr));
            true
        }))
    });
    let waits = Rc::new(Cell::new(0));
    let observed = waits.clone();
    WAIT.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            observed.set(observed.get() + 1);
            if observed.get() == 1 {
                drop(holder.take().expect("graceful release"));
            }
        }))
    });
    let stopped = stop_daemon(&daemon_lock_path(), &daemon_record_path(), STOP_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(stopped, Some(std::process::id()));
    assert_eq!(
        *graceful.borrow(),
        [(std::process::id(), "127.0.0.1:8787".parse().unwrap())]
    );
    assert_eq!(waits.get(), 1);
    assert!(!daemon_lock_held(&daemon_lock_path()));
}

#[tokio::test(flavor = "current_thread")]
async fn stop_escalates_to_signal_after_graceful_shutdown_times_out() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let holder = held("127.0.0.1:8787");
    let mut holder = Some(holder);
    let graceful = Rc::new(Cell::new(0usize));
    let graceful_seen = graceful.clone();
    GRACEFUL_SHUTDOWN.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |_, _| {
            graceful_seen.set(graceful_seen.get() + 1);
            true
        }))
    });
    GRACEFUL_TIMEOUT.with(|hook| hook.set(Some(Duration::ZERO)));
    let signals = Rc::new(RefCell::new(Vec::new()));
    let recorded = signals.clone();
    SIGNAL.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |pid| {
            recorded.borrow_mut().push(pid);
            drop(holder.take().expect("signal release"));
        }))
    });
    WAIT.with(|hook| *hook.borrow_mut() = Some(Box::new(|| {})));
    let stopped = stop_daemon(&daemon_lock_path(), &daemon_record_path(), STOP_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(stopped, Some(std::process::id()));
    assert_eq!(graceful.get(), 1);
    assert_eq!(*signals.borrow(), [std::process::id()]);
    assert!(!daemon_lock_held(&daemon_lock_path()));
}

#[tokio::test(flavor = "current_thread")]
async fn stop_continues_polling_after_escalation_when_timeout_matches_graceful_timeout() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let holder = held("127.0.0.1:8787");
    let mut holder = Some(holder);
    GRACEFUL_SHUTDOWN.with(|hook| *hook.borrow_mut() = Some(Box::new(|_, _| true)));
    // Simulate HTTP taking the full initial budget (or timeout <= graceful_timeout):
    // escalation must still grant the dedicated post-signal wait instead of bailing
    // on the same tick.
    TIMEOUT.with(|hook| hook.set(Some(Duration::ZERO)));
    GRACEFUL_TIMEOUT.with(|hook| hook.set(Some(Duration::ZERO)));
    SIGNAL_GRACE.with(|hook| hook.set(Some(Duration::from_secs(5))));
    let signals = Rc::new(RefCell::new(Vec::new()));
    let recorded = signals.clone();
    SIGNAL.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |pid| recorded.borrow_mut().push(pid)))
    });
    let waits = Rc::new(Cell::new(0usize));
    let observed = waits.clone();
    WAIT.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            observed.set(observed.get() + 1);
            if observed.get() == 2 {
                drop(holder.take().expect("post-signal wait releases holder"));
            }
        }))
    });
    let stopped = stop_daemon(&daemon_lock_path(), &daemon_record_path(), STOP_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(stopped, Some(std::process::id()));
    assert_eq!(*signals.borrow(), [std::process::id()]);
    assert_eq!(
        waits.get(),
        2,
        "polling must continue across the post-signal release window"
    );
    assert!(!daemon_lock_held(&daemon_lock_path()));
}

#[tokio::test(flavor = "current_thread")]
async fn stop_skips_signal_when_daemon_exits_during_http_shutdown_failure() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let mut holder = Some(held("127.0.0.1:8787"));
    GRACEFUL_SHUTDOWN.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |_, _| {
            drop(holder.take().expect("daemon exits while HTTP fails"));
            false
        }))
    });
    // Default SIGNAL hook panics if called.
    let stopped = stop_daemon(&daemon_lock_path(), &daemon_record_path(), STOP_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(stopped, Some(std::process::id()));
    assert!(!daemon_lock_held(&daemon_lock_path()));
}

#[tokio::test(flavor = "current_thread")]
async fn stop_skips_signal_when_daemon_is_replaced_during_http_failure() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let _holder = held("127.0.0.1:8787");
    let mut replacement = read_daemon_record(&daemon_record_path()).unwrap();
    replacement.started_at = "2099-01-01T00:00:00+00:00".into();
    let replacement_bytes = serde_json::to_vec(&replacement).unwrap();
    GRACEFUL_SHUTDOWN.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |_, _| {
            std::fs::write(daemon_record_path(), &replacement_bytes).unwrap();
            false
        }))
    });
    // Default SIGNAL hook panics if called.
    let stopped = stop_daemon(&daemon_lock_path(), &daemon_record_path(), STOP_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(stopped, Some(std::process::id()));
    assert!(daemon_lock_held(&daemon_lock_path()));
}

#[tokio::test(flavor = "current_thread")]
async fn stop_skips_signal_when_daemon_is_replaced_during_graceful_wait() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let _holder = held("127.0.0.1:8787");
    let mut replacement = read_daemon_record(&daemon_record_path()).unwrap();
    replacement.started_at = "2099-01-01T00:00:00+00:00".into();
    let replacement_bytes = serde_json::to_vec(&replacement).unwrap();
    GRACEFUL_SHUTDOWN.with(|hook| *hook.borrow_mut() = Some(Box::new(|_, _| true)));
    GRACEFUL_TIMEOUT.with(|hook| hook.set(Some(Duration::from_secs(5))));
    // Replace the daemon record on the first graceful wait tick; the default
    // SIGNAL hook panics if stop_daemon ever signals the replacement.
    let written = Rc::new(Cell::new(false));
    let written_flag = written.clone();
    WAIT.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            if !written_flag.replace(true) {
                std::fs::write(daemon_record_path(), &replacement_bytes).unwrap();
            }
        }))
    });
    let stopped = stop_daemon(&daemon_lock_path(), &daemon_record_path(), STOP_TIMEOUT)
        .await
        .unwrap();
    assert!(written.get(), "replacement happened during graceful wait");
    assert_eq!(stopped, Some(std::process::id()));
    assert!(daemon_lock_held(&daemon_lock_path()));
}

#[tokio::test(flavor = "current_thread")]
async fn restart_spawns_detached_helper_before_stopping_live_daemon() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let _holder = held("127.0.0.1:8787");
    // Fail loudly if the caller attempts graceful shutdown or signalling before
    // spawning the detached restart helper.
    GRACEFUL_SHUTDOWN.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|pid, addr| {
            panic!("restart caller sent shutdown to {pid} ({addr}) before detaching")
        }))
    });
    let error = restart_devserver_chan(
        HomeWriterGuard::acquire_shared().unwrap(),
        "127.0.0.1:8787".parse().unwrap(),
        false,
        false,
        false,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), RESTART_SPAWN_REACHED);
    assert_spawn_untouched();
    assert!(daemon_lock_held(&daemon_lock_path()));
}

#[tokio::test(flavor = "current_thread")]
async fn unrecorded_holder_keeps_the_start_refusal() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let _holder = held("127.0.0.1:8787");
    std::fs::remove_file(daemon_record_path()).unwrap();
    TIMEOUT.with(|hook| hook.set(Some(Duration::ZERO)));
    let error = start_devserver_chan(
        HomeWriterGuard::acquire_shared().unwrap(),
        "127.0.0.1:8787".parse().unwrap(),
        false,
        false,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), START_REFUSAL);
    assert_spawn_untouched();
    assert!(daemon_lock_held(&daemon_lock_path()));
}

#[tokio::test(flavor = "current_thread")]
async fn record_appearing_during_start_keeps_the_rebind_refusal() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let _holder = held("127.0.0.1:8787");
    let record = std::fs::read(daemon_record_path()).unwrap();
    std::fs::remove_file(daemon_record_path()).unwrap();
    let requested: SocketAddr = "127.0.0.1:9898".parse().unwrap();
    let mut start = Box::pin(start_devserver_chan(
        HomeWriterGuard::acquire_shared().unwrap(),
        requested,
        false,
        false,
        None,
    ));
    assert!(futures::poll!(start.as_mut()).is_pending());
    std::fs::write(daemon_record_path(), record).unwrap();
    let pid = std::process::id();
    assert_eq!(start.await.unwrap_err().to_string(), format!("chan devserver: a self-managed daemon is already running on 127.0.0.1:8787 (pid {pid}); requested {requested}. To rebind, use chan devserver restart --service=chan with the options it was started with (including tunnel options), setting --bind 127.0.0.1 and --port 9898. Use chan devserver stop --service=chan to stop it, or retry with --force to replace it."));
    assert_spawn_untouched();
    assert!(daemon_lock_held(&daemon_lock_path()));
}

#[tokio::test(flavor = "current_thread")]
async fn zero_budget_start_probes_a_free_lock_before_refusing() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    TIMEOUT.with(|hook| hook.set(Some(Duration::ZERO)));
    assert!(!daemon_lock_held(&daemon_lock_path()));
    let error = start_devserver_chan(
        HomeWriterGuard::acquire_shared().unwrap(),
        "127.0.0.1:8787".parse().unwrap(),
        false,
        false,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), SPAWN_REACHED);
}

#[tokio::test(flavor = "current_thread")]
async fn unrecorded_holder_stop_and_force_name_the_lock_without_signalling() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let _holder = held("127.0.0.1:8787");
    std::fs::remove_file(daemon_record_path()).unwrap();
    TIMEOUT.with(|hook| hook.set(Some(Duration::ZERO)));
    let error = stop_devserver_chan(false).await.unwrap_err();
    assert_eq!(error.to_string(), unknown_holder_message());
    let error = start_devserver_chan(
        HomeWriterGuard::acquire_shared().unwrap(),
        "127.0.0.1:8787".parse().unwrap(),
        true,
        false,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), unknown_holder_message());
    let error = run_devserver_restart_child(
        HomeWriterGuard::acquire_shared().unwrap(),
        "127.0.0.1:8787".parse().unwrap(),
        false,
        false,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), unknown_holder_message());
    assert_spawn_untouched();
    assert!(daemon_lock_held(&daemon_lock_path()));
}

#[tokio::test(flavor = "current_thread")]
async fn warm_restart_fails_safe_without_signalling_when_http_shutdown_fails() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let _holder = held("127.0.0.1:8787");
    GRACEFUL_SHUTDOWN.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|_pid, _addr| false));
    });
    SIGNAL.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|pid| {
            panic!("warm restart without --force must not signal pid {pid}");
        }));
    });
    let err = stop_daemon_with_mode(
        &daemon_lock_path(),
        &daemon_record_path(),
        STOP_TIMEOUT,
        StopMode::WarmRestart { force: false },
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("could not confirm warm shutdown"),
        "{err}"
    );
    assert!(daemon_lock_held(&daemon_lock_path()));
}

#[tokio::test(flavor = "current_thread")]
async fn warm_restart_with_force_signals_when_http_shutdown_fails() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let holder = std::rc::Rc::new(std::cell::RefCell::new(Some(held("127.0.0.1:8787"))));
    let signalled = std::rc::Rc::new(std::cell::Cell::new(0u32));
    GRACEFUL_SHUTDOWN.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|_pid, _addr| false));
    });
    {
        let holder = holder.clone();
        let signalled = signalled.clone();
        SIGNAL.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |pid| {
                signalled.set(pid);
                holder.borrow_mut().take();
            }));
        });
    }
    let stopped = stop_daemon_with_mode(
        &daemon_lock_path(),
        &daemon_record_path(),
        STOP_TIMEOUT,
        StopMode::WarmRestart { force: true },
    )
    .await
    .unwrap();
    assert_eq!(stopped, Some(std::process::id()));
    assert_eq!(signalled.get(), std::process::id());
}

#[cfg(target_os = "linux")]
mod linux_identity {
    use super::*;
    use chan_workspace::daemon_lock::{is_record_live, DaemonRecordCheck, DaemonRecordReason};
    use std::io::{Read, Write};

    struct UnrelatedChild {
        pid: u32,
        input: Option<std::process::ChildStdin>,
        done: std::sync::mpsc::Receiver<std::io::Result<std::process::ExitStatus>>,
        reaper: Option<std::thread::JoinHandle<()>>,
    }

    impl UnrelatedChild {
        fn ready() -> Self {
            let mut child = Command::new("/bin/sh")
                .args(["-c", "printf 'READY\\n'; IFS= read -r release"])
                .env_clear()
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn unrelated child");
            let mut output = child.stdout.take().unwrap();
            let input = child.stdin.take();
            let pid = child.id();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let reaper = std::thread::spawn(move || {
                let mut bytes = [0; 6];
                let result = output.read_exact(&mut bytes).map(|()| bytes);
                let _ = ready_tx.send(result);
                let _ = done_tx.send(child.wait());
            });
            let fixture = Self {
                pid,
                input,
                done: done_rx,
                reaper: Some(reaper),
            };
            assert_eq!(
                ready_rx
                    .recv_timeout(Duration::from_secs(10))
                    .expect("unrelated child becomes ready")
                    .expect("read child readiness"),
                *b"READY\n"
            );
            fixture
        }
    }

    impl Drop for UnrelatedChild {
        fn drop(&mut self) {
            if let Some(mut input) = self.input.take() {
                let _ = input.write_all(b"release\n");
            }
            let status = self.done.recv_timeout(Duration::from_secs(10));
            if status.is_ok() {
                self.reaper
                    .take()
                    .unwrap()
                    .join()
                    .expect("join child reaper");
            }
            if !std::thread::panicking() {
                assert!(status
                    .expect("bounded unrelated-child exit")
                    .expect("reap unrelated child")
                    .success());
            }
        }
    }

    fn decisive_check(lock_path: &Path, record: &DaemonRecord) -> DaemonRecordCheck {
        for attempt in 1..=64 {
            let check = corroborate_daemon_record(lock_path, record);
            let DaemonRecordMethod::TwoFacts {
                reason:
                    reason @ (DaemonRecordReason::NoMatchingFlock
                    | DaemonRecordReason::MatchingFlockAmbiguous),
            } = check.method
            else {
                return check;
            };
            assert!(
                attempt < 64,
                "daemon lock table did not decide after 64 checks: {reason:?}"
            );
        }
        unreachable!("the final unavailable reading panics")
    }

    fn rewritten_record_is_not_the_holder(dir: &Path) {
        let lock_path = dir.join("daemon.lock");
        let record_path = dir.join("daemon.json");
        let holder =
            match DaemonLock::acquire(&lock_path, &record_path, "127.0.0.1:8787", false).unwrap() {
                DaemonAcquire::Daemon(holder) => holder,
                DaemonAcquire::Running(_) => panic!("fixture lock must be free"),
            };
        let mut record = read_daemon_record(&record_path).unwrap();
        assert!(
            live_record(&lock_path, &record),
            "the actual holder is live"
        );
        assert_eq!(
            decisive_check(&lock_path, &record),
            DaemonRecordCheck {
                live: true,
                method: DaemonRecordMethod::LinuxProcLocks {
                    holder_pid: std::process::id()
                },
            },
            "the filesystem exposes the actual flock owner"
        );
        let unrelated = UnrelatedChild::ready();
        record.pid = unrelated.pid;
        std::fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();
        let rewritten = read_daemon_record(&record_path).unwrap();
        assert!(daemon_lock_held(&lock_path), "the holder keeps its flock");
        assert!(is_record_live(&rewritten), "the unrelated child is alive");
        assert!(
            !decisive_check(&lock_path, &rewritten).live,
            "a live unrelated pid does not own the held daemon flock"
        );
        drop(unrelated);
        drop(holder);
    }

    #[test]
    fn live_record_rejects_unrelated_pid_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        rewritten_record_is_not_the_holder(dir.path());
    }

    #[test]
    fn live_record_rejects_unrelated_pid_on_tmpfs() {
        let dir = tempfile::tempdir_in("/dev/shm").expect("Linux tmpfs fixture");
        rewritten_record_is_not_the_holder(dir.path());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mismatched_record_is_not_signalled_and_keeps_the_bounded_wait() {
        let _hooks = Hooks::new();
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("daemon.lock");
        let path = dir.path().join("daemon.json");
        let holder = match DaemonLock::acquire(&lock, &path, "127.0.0.1:8787", false).unwrap() {
            DaemonAcquire::Daemon(holder) => holder,
            DaemonAcquire::Running(_) => panic!("private fixture lock is free"),
        };
        let unrelated = UnrelatedChild::ready();
        let mut record = read_daemon_record(&path).unwrap();
        record.pid = unrelated.pid;
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        let signals = Rc::new(RefCell::new(Vec::new()));
        let observed = signals.clone();
        SIGNAL.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |pid| observed.borrow_mut().push(pid)))
        });
        let error = stop_daemon(&lock, &path, Duration::ZERO)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "is held by a process that wrote no pidfile and did not release it within 15s"
            ),
            "mismatched owner uses the bounded unknown-holder refusal: {error}"
        );
        assert!(error.contains(&lock.display().to_string()));
        assert!(
            signals.borrow().is_empty(),
            "unrelated child must never be signalled"
        );
        assert!(is_record_live(&record));
        let waits = Rc::new(Cell::new(0));
        let observed = waits.clone();
        let mut holder = Some(holder);
        WAIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                observed.set(observed.get() + 1);
                drop(holder.take().expect("one wait releases the holder"));
            }))
        });
        assert_eq!(stop_daemon(&lock, &path, STOP_TIMEOUT).await.unwrap(), None);
        assert_eq!(waits.get(), 1, "stop waits for the actual holder's release");
        assert!(
            signals.borrow().is_empty(),
            "waiting never signals the unrelated child"
        );
        assert!(!daemon_lock_held(&lock));
    }

    const FLOCK_CHILD_ENV: &str = "CHAN_TEST_FLOCK_HOLDER_PATH";

    #[test]
    #[ignore = "child process helper for linux_identity flock takeover tests"]
    fn flock_holder_child() {
        let Ok(lock_path) = std::env::var(FLOCK_CHILD_ENV) else {
            return;
        };
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .expect("open flock target");
        file.try_lock().expect("acquire exclusive flock in child");
        println!("\nREADY");
        std::io::stdout().flush().expect("flush readiness");
        let _ = std::io::stdin().read_exact(&mut [0]);
        drop(file);
    }

    struct FlockHolderChild {
        child: Child,
        stdin: Option<std::process::ChildStdin>,
        stdout: Option<std::process::ChildStdout>,
    }

    impl FlockHolderChild {
        fn take(lock_path: &Path) -> Self {
            use std::io::BufRead;
            let mut child = Command::new(std::env::current_exe().expect("current test exe"))
                .args([
                    "--ignored",
                    "--exact",
                    "--nocapture",
                    "devserver_daemon::lifecycle_tests::linux_identity::flock_holder_child",
                ])
                .env(FLOCK_CHILD_ENV, lock_path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn flock holder child");
            let stdin = child.stdin.take();
            let stdout = child.stdout.take().expect("child stdout");
            let mut reader = std::io::BufReader::new(stdout);
            let mut line = String::new();
            while line.trim() != "READY" {
                line.clear();
                assert_ne!(
                    reader.read_line(&mut line).expect("read child readiness"),
                    0,
                    "flock holder child exited before READY"
                );
            }
            Self {
                child,
                stdin,
                stdout: Some(reader.into_inner()),
            }
        }
    }

    impl Drop for FlockHolderChild {
        fn drop(&mut self) {
            drop(self.stdin.take());
            let status = self.child.wait().expect("reap flock holder child");
            drop(self.stdout.take());
            if !std::thread::panicking() {
                assert!(status.success(), "flock holder child failed: {status:?}");
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fallback_signal_skips_when_lock_is_reclaimed_during_http_failure() {
        let dir = tempfile::tempdir().unwrap();
        let _hooks = Hooks::new();
        let lock = dir.path().join("daemon.lock");
        let path = dir.path().join("daemon.json");
        let holder = match DaemonLock::acquire(&lock, &path, "127.0.0.1:8787", false).unwrap() {
            DaemonAcquire::Daemon(holder) => holder,
            DaemonAcquire::Running(_) => panic!("private fixture lock is free"),
        };
        let mut holder = Some(holder);
        let takeover: Rc<RefCell<Option<FlockHolderChild>>> = Rc::new(RefCell::new(None));
        let takeover_hook = takeover.clone();
        let lock_for_hook = lock.clone();
        GRACEFUL_SHUTDOWN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |_, _| {
                // Drop original holder (removing daemon.json) and have a
                // different process claim daemon.lock without writing a new
                // daemon.json: replaced_by_other_daemon stays false, so only
                // the pre-signal live_record re-check prevents signalling.
                drop(holder.take().expect("release original holder"));
                *takeover_hook.borrow_mut() = Some(FlockHolderChild::take(&lock_for_hook));
                false
            }))
        });
        // Default SIGNAL hook panics if called.
        let stopped = stop_daemon(&lock, &path, STOP_TIMEOUT).await.unwrap();
        assert_eq!(stopped, Some(std::process::id()));
        assert!(takeover.borrow().is_some());
        assert!(daemon_lock_held(&lock));
        assert!(read_daemon_record(&path).is_none());
        drop(takeover.borrow_mut().take());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn escalation_signal_skips_when_lock_is_reclaimed_during_graceful_wait() {
        let dir = tempfile::tempdir().unwrap();
        let _hooks = Hooks::new();
        let lock = dir.path().join("daemon.lock");
        let path = dir.path().join("daemon.json");
        let holder = match DaemonLock::acquire(&lock, &path, "127.0.0.1:8787", false).unwrap() {
            DaemonAcquire::Daemon(holder) => holder,
            DaemonAcquire::Running(_) => panic!("private fixture lock is free"),
        };
        let mut holder = Some(holder);
        let takeover: Rc<RefCell<Option<FlockHolderChild>>> = Rc::new(RefCell::new(None));
        let takeover_hook = takeover.clone();
        let lock_for_hook = lock.clone();
        GRACEFUL_SHUTDOWN.with(|hook| *hook.borrow_mut() = Some(Box::new(|_, _| true)));
        GRACEFUL_TIMEOUT.with(|hook| hook.set(Some(Duration::from_millis(200))));
        WAIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                if let Some(original) = holder.take() {
                    // Drop original holder (removing daemon.json) and let
                    // another process take daemon.lock without writing a
                    // record, then cross escalate_at so escalation hits the
                    // live_record re-check directly.
                    drop(original);
                    *takeover_hook.borrow_mut() = Some(FlockHolderChild::take(&lock_for_hook));
                    std::thread::sleep(Duration::from_millis(250));
                }
            }))
        });
        // Default SIGNAL hook panics if called.
        let stopped = stop_daemon(&lock, &path, STOP_TIMEOUT).await.unwrap();
        assert_eq!(stopped, Some(std::process::id()));
        assert!(takeover.borrow().is_some());
        assert!(daemon_lock_held(&lock));
        assert!(read_daemon_record(&path).is_none());
        drop(takeover.borrow_mut().take());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn warm_restart_without_force_refuses_signal_and_with_force_uses_kill() {
    let dir = tempfile::tempdir().unwrap();
    let _hooks = Hooks::new();
    let lock = dir.path().join("daemon.lock");
    let path = dir.path().join("daemon.json");
    let holder = match DaemonLock::acquire(&lock, &path, "127.0.0.1:8787", false).unwrap() {
        DaemonAcquire::Daemon(holder) => holder,
        DaemonAcquire::Running(_) => panic!("private fixture lock is free"),
    };
    let holder_cell = Rc::new(RefCell::new(Some(holder)));
    let recorded = Rc::new(RefCell::new(Vec::<(u32, bool)>::new()));

    // Without --force, failed warm POST must bail without sending ANY signal.
    let err = stop_daemon_with_mode(
        &lock,
        &path,
        STOP_TIMEOUT,
        StopMode::WarmRestart { force: false },
    )
    .await
    .unwrap_err();
    assert!(err
        .to_string()
        .contains("live terminal sessions were left untouched"));
    assert!(daemon_lock_held(&lock));

    // With --force, failed warm POST must send crash-grade SIGKILL (force_kill == true).
    let rec_clone = recorded.clone();
    let hold_clone = holder_cell.clone();
    SIGNAL_KIND.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |pid, force_kill| {
            rec_clone.borrow_mut().push((pid, force_kill));
            drop(hold_clone.borrow_mut().take());
        }))
    });
    let stopped = stop_daemon_with_mode(
        &lock,
        &path,
        STOP_TIMEOUT,
        StopMode::WarmRestart { force: true },
    )
    .await
    .unwrap();
    assert_eq!(stopped, Some(std::process::id()));
    assert_eq!(*recorded.borrow(), vec![(std::process::id(), true)]);

    // Destructive stop keeps graceful SIGTERM (force_kill == false).
    let holder2 = match DaemonLock::acquire(&lock, &path, "127.0.0.1:8787", false).unwrap() {
        DaemonAcquire::Daemon(holder) => holder,
        DaemonAcquire::Running(_) => panic!("private fixture lock is free"),
    };
    *holder_cell.borrow_mut() = Some(holder2);
    recorded.borrow_mut().clear();
    let stopped = stop_daemon_with_mode(&lock, &path, STOP_TIMEOUT, StopMode::Destructive)
        .await
        .unwrap();
    assert_eq!(stopped, Some(std::process::id()));
    assert_eq!(*recorded.borrow(), vec![(std::process::id(), false)]);
}

#[tokio::test(flavor = "current_thread")]
async fn warm_restart_falls_back_to_terminate_on_legacy_404_405() {
    let dir = tempfile::tempdir().unwrap();
    let _hooks = Hooks::new();
    let lock = dir.path().join("daemon.lock");
    let path = dir.path().join("daemon.json");
    let holder = match DaemonLock::acquire(&lock, &path, "127.0.0.1:8787", false).unwrap() {
        DaemonAcquire::Daemon(holder) => holder,
        DaemonAcquire::Running(_) => panic!("private fixture lock is free"),
    };
    let holder_cell = Rc::new(RefCell::new(Some(holder)));
    SHUTDOWN_OUTCOME.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|_, _| {
            crate::devserver::management::ShutdownRequestOutcome::LegacyUnsupported
        }))
    });
    let signals = Rc::new(RefCell::new(Vec::new()));
    let recorded = signals.clone();
    let release = holder_cell.clone();
    SIGNAL_KIND.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |pid, force_kill| {
            recorded.borrow_mut().push((pid, force_kill));
            drop(release.borrow_mut().take());
        }))
    });
    WAIT.with(|hook| *hook.borrow_mut() = Some(Box::new(|| {})));

    // Even without --force, a 404/405 legacy daemon falls back to terminate
    // (force_kill = false) cleanly for one-release v0.140 -> v0.141 upgrades.
    let stopped = stop_daemon_with_mode(
        &lock,
        &path,
        STOP_TIMEOUT,
        StopMode::WarmRestart { force: false },
    )
    .await
    .unwrap();
    assert_eq!(stopped, Some(std::process::id()));
    assert_eq!(*signals.borrow(), vec![(std::process::id(), false)]);
}

#[tokio::test(flavor = "current_thread")]
async fn warm_restart_without_force_refuses_sigkill_when_graceful_times_out() {
    let dir = tempfile::tempdir().unwrap();
    let _hooks = Hooks::new();
    let lock = dir.path().join("daemon.lock");
    let path = dir.path().join("daemon.json");
    let _holder = match DaemonLock::acquire(&lock, &path, "127.0.0.1:8787", false).unwrap() {
        DaemonAcquire::Daemon(holder) => holder,
        DaemonAcquire::Running(_) => panic!("private fixture lock is free"),
    };
    GRACEFUL_SHUTDOWN.with(|hook| *hook.borrow_mut() = Some(Box::new(|_, _| true)));
    GRACEFUL_TIMEOUT.with(|hook| hook.set(Some(Duration::ZERO)));
    WAIT.with(|hook| *hook.borrow_mut() = Some(Box::new(|| {})));

    // Without --force, a slow acknowledged warm drain must refuse instead of
    // escalating to SIGKILL.
    let err = stop_daemon_with_mode(
        &lock,
        &path,
        STOP_TIMEOUT,
        StopMode::WarmRestart { force: false },
    )
    .await
    .expect_err("slow warm restart without --force must bail without signalling");
    assert!(err.to_string().contains("retry with --force"));
}

#[tokio::test(flavor = "current_thread")]
async fn restart_child_consumes_force_once_before_starting_replacement() {
    let _env = crate::test_env::ChanTestEnv::new();
    let _hooks = Hooks::new();
    let lock = daemon_lock_path();
    let path = daemon_record_path();
    let holder = match DaemonLock::acquire(&lock, &path, "127.0.0.1:8787", false).unwrap() {
        DaemonAcquire::Daemon(holder) => holder,
        DaemonAcquire::Running(_) => panic!("private fixture lock is free"),
    };
    let holder_cell = Rc::new(RefCell::new(Some(holder)));
    let signals = Rc::new(RefCell::new(Vec::new()));
    let recorded = signals.clone();
    let release = holder_cell.clone();
    let lock_for_race = lock.clone();
    let path_for_race = path.clone();
    let raced_holder: Rc<RefCell<Option<DaemonLock>>> = Rc::new(RefCell::new(None));
    let raced_store = raced_holder.clone();

    SIGNAL_KIND.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |pid, force_kill| {
            recorded.borrow_mut().push((pid, force_kill));
            // Drop the original daemon lock on first signal, then simulate a
            // newly-raced daemon taking the lock right after stop finishes.
            drop(release.borrow_mut().take());
            let new_holder =
                match DaemonLock::acquire(&lock_for_race, &path_for_race, "127.0.0.1:8788", false)
                    .unwrap()
                {
                    DaemonAcquire::Daemon(h) => h,
                    DaemonAcquire::Running(_) => panic!("raced lock should be free"),
                };
            *raced_store.borrow_mut() = Some(new_holder);
        }))
    });
    WAIT.with(|hook| *hook.borrow_mut() = Some(Box::new(|| {})));

    let writer = HomeWriterGuard::acquire_shared().unwrap();
    // Run the restart child with force=true: stop phase signals ONCE, and
    // start_devserver_chan runs with force=false so it refuses the raced
    // daemon on a different address instead of signalling a second time.
    let err =
        run_devserver_restart_child(writer, "127.0.0.1:8787".parse().unwrap(), true, false, None)
            .await
            .expect_err("start phase with force=false must refuse raced daemon");
    assert!(
        err.to_string().contains("127.0.0.1:8788"),
        "expected address mismatch refusal naming raced daemon, got: {err}"
    );
    assert_eq!(
        signals.borrow().len(),
        1,
        "force must be consumed once during stop, never re-signalling replacement"
    );
    drop(raced_holder);
}

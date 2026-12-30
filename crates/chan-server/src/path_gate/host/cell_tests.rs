use std::sync::mpsc;
use std::sync::{Arc, Weak};
use std::time::Duration;

use chan_workspace::{Library, WatchEvent};
use tokio::sync::{broadcast, watch};

use super::cell::CellHandle;
use crate::path_gate::WorkspaceCell;
#[cfg(unix)]
use crate::{route_builder, ServeConfig};

/// How long a hold of the cell lasts when the test does not let it go,
/// and how long a wait the test ends lasts at most. A green run ends
/// every such wait by the order of its events, long before this; a run
/// whose task makes an unbounded wait for the cell on the runtime's only
/// worker ends here, red and not hung. A bounded wait that then goes on
/// is read against a control probe timed in the same run instead.
const HANG_GUARD: Duration = Duration::from_secs(60);

/// Hold `cell`'s write guard on a thread of its own until the returned
/// sender is used or dropped, or [`HANG_GUARD`] passes. Joining the
/// thread answers whether the test let the guard go: false when the hold
/// ran out by itself, which only an unbounded wait for the cell reaches.
fn hold_until_let_go(
    cell: &Arc<crate::path_gate::WorkspaceCellLock>,
) -> (mpsc::Sender<()>, std::thread::JoinHandle<bool>) {
    let writer_cell = Arc::clone(cell);
    let (ready, held) = mpsc::sync_channel(0);
    let (release, released) = mpsc::channel::<()>();
    let writer = std::thread::spawn(move || {
        let _guard = writer_cell.blocking_write();
        ready.send(()).expect("signal the held write guard");
        !matches!(
            released.recv_timeout(HANG_GUARD),
            Err(mpsc::RecvTimeoutError::Timeout)
        )
    });
    held.recv().expect("the writer holds the workspace cell");
    (release, writer)
}

/// A cell over an empty workspace with a live indexer, and that indexer.
fn bound_cell() -> (
    [tempfile::TempDir; 2],
    Arc<crate::path_gate::WorkspaceCellLock>,
    Arc<crate::path_gate::indexer::Indexer>,
) {
    let cfg = tempfile::tempdir().expect("config dir");
    let root = tempfile::tempdir().expect("workspace root");
    let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
    library
        .register_workspace(root.path())
        .expect("register workspace");
    let workspace = library.open_workspace(root.path()).expect("open workspace");
    let (index_tx, index_rx) = broadcast::channel::<WatchEvent>(1);
    // Keep the channel open for the indexer's lifetime; the test never
    // sends on it.
    std::mem::forget(index_tx);
    let indexer = Arc::new(crate::path_gate::indexer::Indexer::spawn(
        workspace.clone(),
        index_rx,
        false,
        chan_workspace::SearchAggression::Conservative,
        Arc::new(chan_workspace::NoProgress),
        tokio::sync::broadcast::channel(1).0,
    ));
    let cell = Arc::new(tokio::sync::RwLock::new(Some(WorkspaceCell {
        workspace,
        watch_handle: None,
        indexer: Arc::clone(&indexer),
    })));
    ([cfg, root], cell, indexer)
}

/// How many times a pin times its probe beside the held cell, and the
/// same probe with nothing held; it compares the fastest probe with the
/// median control.
const PROBES: usize = 5;

/// Run `call` on a thread of its own and wait for its answer, at most
/// [`HANG_GUARD`]: the answer, the time from the spawn to the answer, and
/// the thread, which the caller joins once nothing it holds can keep the
/// call waiting.
fn answered_on_a_thread<T: Send + 'static>(
    call: impl FnOnce() -> T + Send + 'static,
) -> (
    Result<T, mpsc::RecvTimeoutError>,
    Duration,
    std::thread::JoinHandle<()>,
) {
    let (answered, answer) = mpsc::channel();
    let started = std::time::Instant::now();
    let thread = std::thread::spawn(move || {
        let _ = answered.send(call());
    });
    let answer = answer.recv_timeout(HANG_GUARD);
    (answer, started.elapsed(), thread)
}

/// A timer spawned on the runtime behind whatever the caller spawned
/// before it: how long it took to fire. On a runtime of one worker, a
/// task ahead of it that waits on the worker holds it back by that wait.
async fn a_timer_behind() -> Duration {
    let started = std::time::Instant::now();
    let (fired, progress) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let _ = fired.send(());
    });
    progress.await.expect("the timer task");
    started.elapsed()
}

/// The stop's side task over `cell`, its signal already fired, and the
/// sender that keeps the signal's channel open.
fn the_stop_over(
    cell: &Arc<crate::path_gate::WorkspaceCellLock>,
) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
    let (shutdown, signal) = watch::channel(false);
    shutdown.send(true).expect("signal the stop");
    let stop = crate::path_gate::session::test_cancel_reindex_over(cell, signal);
    (shutdown, stop)
}

/// The stop's side task beside a cell that a storage reset or a metadata
/// import holds when the signal fires: it keeps no runtime worker while
/// it waits, and cancels the reindex once the cell is let go.
///
/// Unrelated async work, a timer behind the stop's task on the
/// runtime's only worker, runs while the cell is still held, since the
/// test lets the hold go only after it has, and at the pace of the same
/// timer behind a stop over a free cell, timed in turn with it. A task
/// that makes an unbounded wait for the cell on that worker stops the
/// timer too, so the hold runs out by itself instead, and the test reads
/// that; one that waits on the worker for a while and then goes on holds
/// each timer back by that while. Each turn holds a cell of its own and
/// lets it go, and its stop ends, before the next control runs, so no
/// stop beside a hold is left to slow a control.
#[tokio::test(flavor = "current_thread")]
async fn the_stops_reindex_cancel_beside_a_held_cell_keeps_no_worker_and_cancels_once_let_go() {
    use crate::path_gate::doc_sessions::held_cell;
    let (_control_dirs, free_cell, _free_indexer) = bound_cell();
    let mut free = Vec::new();
    let mut beside = Vec::new();
    for _ in 0..PROBES {
        let (_shutdown, stop) = the_stop_over(&free_cell);
        free.push(a_timer_behind().await);
        tokio::time::timeout(HANG_GUARD, stop)
            .await
            .expect("fixture: the stop over a free cell did not end")
            .expect("the stop's task");

        let (_dirs, cell, indexer) = bound_cell();
        let (release, writer) = hold_until_let_go(&cell);
        // Scheduled first: a wait for the cell here parks the only
        // worker, and the timer behind it cannot fire.
        let (_shutdown, stop) = the_stop_over(&cell);
        beside.push(a_timer_behind().await);
        let cancelled_while_held = indexer.cancel_requested();
        let _ = release.send(());
        let let_go_by_the_test = writer.join().expect("workspace cell writer");
        assert!(
            let_go_by_the_test,
            "the stop's wait for the workspace cell starved unrelated async progress"
        );
        assert!(
            !cancelled_while_held,
            "fixture: the reindex was cancelled while the cell was held"
        );
        tokio::time::timeout(HANG_GUARD, stop)
            .await
            .expect("the stop's task did not end once the cell was let go")
            .expect("the stop's task");
        assert!(
            indexer.cancel_requested(),
            "the stop did not cancel the reindex once the cell was let go"
        );
    }

    let (free, beside) = (held_cell::median(free), held_cell::fastest(beside));
    assert!(
        held_cell::at_the_controls_pace(beside, free),
        "the stop's wait for a held workspace cell held unrelated async work \
         back: its timer took {beside:?} at the fastest, beside a stop over a free cell {free:?}"
    );
}

/// The stop's side task handed a receiver subscribed once the signal had
/// already fired, as a serve's is where the control socket took a close
/// while the tenant was assembled: it cancels the reindex at once, and
/// does not wait for another change of the signal.
#[tokio::test]
async fn the_stops_reindex_cancel_subscribed_after_the_signal_fired_cancels_at_once() {
    let (_dirs, cell, indexer) = bound_cell();
    let (shutdown, _held) = watch::channel(false);
    shutdown.send(true).expect("a receiver is held");
    let stop = crate::path_gate::session::test_cancel_reindex_over(&cell, shutdown.subscribe());
    tokio::time::timeout(HANG_GUARD, stop)
        .await
        .expect("the stop's task did not end for a signal fired before it subscribed")
        .expect("the stop's task");
    assert!(
        indexer.cancel_requested(),
        "the stop did not cancel the reindex"
    );
    // Held through the wait: a sender dropped meanwhile would end a wait
    // for a change of the signal as well.
    drop(shutdown);
}

/// The host's look at a tenant's workspace beside a cell that a storage
/// reset or a metadata import holds: none at once, and the workspace
/// once the cell is let go.
///
/// "At once" is read two ways. By order: each look answers while the
/// hold is still in place, since the test lets go only once it has the
/// answer. By pace: the looks beside the hold take no longer than looks
/// at the free cell timed between them, so a look that waits for the
/// cell for a while and then answers none reds too. Each look runs on a
/// thread of its own, so one that makes an unbounded wait for the cell
/// ends this test red at the hang guard and not hung.
#[tokio::test]
async fn the_hosts_look_at_a_held_cell_answers_none_at_once_and_the_workspace_once_let_go() {
    use crate::path_gate::doc_sessions::held_cell;
    use chan_library::WorkspaceCellHandle;
    let (_dirs, cell, _indexer) = bound_cell();
    let handle = Arc::new(CellHandle {
        cell: Arc::clone(&cell),
        state: Weak::new(),
    });
    let look = || {
        let looking = Arc::clone(&handle);
        answered_on_a_thread(move || looking.workspace().is_some())
    };
    let mut free = Vec::new();
    let mut beside = Vec::new();
    for _ in 0..PROBES {
        let (answer, took, thread) = look();
        // Checked before the join: a look at a free cell that never
        // answers reds here rather than holding the join.
        assert_eq!(answer, Ok(true), "fixture: the look at a free cell");
        thread.join().expect("the look's thread");
        free.push(took);
        let hold = held_cell::hold(&cell);
        let (answer, took, thread) = look();
        drop(hold);
        thread.join().expect("the look's thread");
        assert_eq!(
            answer,
            Ok(false),
            "the host's look at a held workspace cell did not answer none while it was held"
        );
        beside.push(took);
    }

    let (free, beside) = (held_cell::median(free), held_cell::fastest(beside));
    assert!(
        held_cell::at_the_controls_pace(beside, free),
        "the host's look at a held workspace cell took {beside:?} at the fastest, past the pace \
         of a look at the free cell, {free:?}: it did not answer none at once"
    );
    assert!(
        handle.workspace().is_some(),
        "the host's look did not answer the workspace once the cell was let go"
    );
}

/// The host's reindex cancel beside a held cell returns at once and
/// reaches no indexer, and cancels once the cell is let go. As with the
/// look, "at once" is that it returns while the hold is still in place,
/// and at the pace of a cancel of a free cell timed between; that cell
/// is another one, since a cancel there reaches its indexer.
#[tokio::test]
async fn the_hosts_reindex_cancel_beside_a_held_cell_returns_at_once_and_cancels_once_let_go() {
    use crate::path_gate::doc_sessions::held_cell;
    use chan_library::WorkspaceCellHandle;
    let (_dirs, cell, indexer) = bound_cell();
    let (_control_dirs, free_cell, _free_indexer) = bound_cell();
    let handle = Arc::new(CellHandle {
        cell: Arc::clone(&cell),
        state: Weak::new(),
    });
    let free_handle = Arc::new(CellHandle {
        cell: free_cell,
        state: Weak::new(),
    });
    let cancel = |handle: &Arc<CellHandle>| {
        let cancelling = Arc::clone(handle);
        answered_on_a_thread(move || cancelling.cancel_reindex())
    };
    let mut free = Vec::new();
    let mut beside = Vec::new();
    for _ in 0..PROBES {
        let (answer, took, thread) = cancel(&free_handle);
        // Checked before the join, as for the look.
        assert_eq!(answer, Ok(()), "fixture: the cancel of a free cell");
        thread.join().expect("the cancel's thread");
        free.push(took);
        let hold = held_cell::hold(&cell);
        let (answer, took, thread) = cancel(&handle);
        let cancelled_while_held = indexer.cancel_requested();
        drop(hold);
        thread.join().expect("the cancel's thread");
        assert_eq!(
            answer,
            Ok(()),
            "the host's reindex cancel waited for a held workspace cell"
        );
        assert!(
            !cancelled_while_held,
            "the host's reindex cancel reached the indexer of a held cell"
        );
        beside.push(took);
    }

    let (free, beside) = (held_cell::median(free), held_cell::fastest(beside));
    assert!(
        held_cell::at_the_controls_pace(beside, free),
        "the host's reindex cancel beside a held workspace cell took {beside:?} at the fastest, \
         past the pace of a cancel of a free cell, {free:?}: it did not return at once"
    );
    handle.cancel_reindex();
    assert!(
        indexer.cancel_requested(),
        "the host's reindex cancel did not cancel once the cell was let go"
    );
}

/// The host's calls into the tenant at `stored`, spawned ahead of a
/// timer on a runtime of one worker: what they answered (the workspace
/// read mounted, the open handed the mount back), and how long they and
/// the timer behind them took from the spawn. A call that waits on the
/// worker holds the timer back with it.
#[cfg(unix)]
async fn the_hosts_calls_and_a_timer(
    host: &Arc<chan_library::WorkspaceHost>,
    stored: &std::path::Path,
    config: &ServeConfig,
) -> ((bool, bool), Duration) {
    let started = std::time::Instant::now();
    // Scheduled first: a wait for the cell here parks the only worker,
    // and the timer behind it cannot fire.
    let calls = tokio::spawn({
        let host = Arc::clone(host);
        let stored = stored.to_path_buf();
        let config = config.clone();
        async move {
            let mounted = host.is_workspace_mounted_by_key(&stored);
            host.cancel_all_reindex();
            let handed_back = host
                .open_or_get_registered_workspace(&stored, config)
                .await
                .is_ok();
            (mounted, handed_back)
        }
    });
    a_timer_behind().await;
    let answers = tokio::time::timeout(HANG_GUARD, calls)
        .await
        .expect("the host's calls did not answer")
        .expect("the host's calls");
    (answers, started.elapsed())
}

/// While a storage reset holds a mounted tenant's cell, the host's calls
/// into that tenant keep no runtime worker: the workspace reads mounted
/// by the root its registry row stores, the reindex cancel of every
/// tenant returns, and an open of the mounted root hands the mount back
/// without its revalidation.
///
/// The reset is held past its admission by its test gate. The calls
/// answer, and unrelated async work behind them on the runtime's only
/// worker runs, while the gate still holds, since the test lets it go
/// only after both, and at the pace of the same calls into the tenant
/// before the reset, when its cell was free. Calls that make an
/// unbounded wait for the cell hold the gate until it runs out by
/// itself, which the test reads from its release, red and not hung;
/// calls that wait on the worker for a while and then go on hold the
/// timer back by that while, past the free cell's pace.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn the_hosts_calls_into_a_tenant_whose_cell_a_reset_holds_keep_no_worker() {
    use crate::path_gate::doc_sessions::held_cell;
    use tower::ServiceExt;
    let cfg = tempfile::tempdir().expect("config dir");
    let root = tempfile::tempdir().expect("workspace root");
    let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
    let stored = library
        .register_workspace(root.path())
        .expect("register workspace")
        .root_path;
    let host = Arc::new(chan_library::WorkspaceHost::new(library, route_builder()));
    let config = ServeConfig {
        addr: "127.0.0.1:0".parse().expect("address"),
        no_token: true,
        prefix: "/held".to_string(),
        idle_timeout: None,
        open_browser: false,
        search_aggression: None,
        settings_disabled: false,
        verbose: false,
    };
    host.open_or_get_registered_workspace(&stored, config.clone())
        .await
        .expect("mount the workspace");
    let mut free = Vec::new();
    for _ in 0..PROBES {
        let (answers, took) = the_hosts_calls_and_a_timer(&host, &stored, &config).await;
        assert_eq!(
            answers,
            (true, true),
            "fixture: the host's calls into the tenant before the reset"
        );
        free.push(took);
    }

    let (entered, held) = tokio::sync::oneshot::channel();
    let (release, released) = mpsc::channel();
    crate::path_gate::lifecycle::metadata::install_test_session_close_gate(
        &stored, entered, released,
    );
    let reset = axum::http::Request::post("/held/api/storage/reset")
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(r#"{"mode":"workspace"}"#))
        .expect("the reset's request");
    let mut resetting = tokio::spawn(Arc::clone(&host).router().oneshot(reset));
    // Admission and teardown before the gate can take arbitrarily long
    // on a loaded host. Read its arrival, or a reset that ended without
    // arriving, rather than timing that fixture work.
    tokio::select! {
        entered = held => entered.expect("fixture: the reset's gate was dropped"),
        result = &mut resetting => panic!("fixture: the reset ended before its hold: {result:?}"),
    }

    let mut beside = Vec::new();
    let mut answers = Vec::new();
    for _ in 0..PROBES {
        let (answered, took) = the_hosts_calls_and_a_timer(&host, &stored, &config).await;
        answers.push(answered);
        beside.push(took);
    }
    let look_while_held = host.live_workspace(&stored).is_some();
    // A gate that ran out by itself has dropped its receiver.
    let let_go_by_the_test = release.send(()).is_ok();
    assert!(
        let_go_by_the_test,
        "the host's calls or unrelated async progress waited for a held workspace cell: \
         the reset's gate ran out by itself"
    );
    let reset_status = tokio::time::timeout(HANG_GUARD, resetting)
        .await
        .expect("the reset did not answer once its gate was released")
        .expect("the reset's task")
        .expect("the reset's response")
        .status();

    assert!(
        answers.iter().all(|answered| *answered == (true, true)),
        "beside a held cell: (the workspace read mounted, the open handed the mount back) \
         for each call: {answers:?}"
    );
    assert!(
        !look_while_held,
        "fixture: the cell was not held while the host's calls ran"
    );
    let (free, beside) = (held_cell::median(free), held_cell::fastest(beside));
    assert!(
        held_cell::at_the_controls_pace(beside, free),
        "the host's calls into a tenant whose cell a reset holds held unrelated async \
         work back: they and a timer took {beside:?} at the fastest, against {free:?} with the cell free"
    );
    assert_eq!(
        reset_status,
        axum::http::StatusCode::OK,
        "fixture: the reset did not complete"
    );
    assert!(
        host.live_workspace(&stored).is_some(),
        "the host's look did not answer the workspace once the reset let its cell go"
    );
    host.close_workspace("/held", true)
        .await
        .expect("close the workspace");
}

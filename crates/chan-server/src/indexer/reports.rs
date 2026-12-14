//! Aggregate consumers share a report job while ordinary graph and file
//! readers can answer from a complete snapshot or just the selected file.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chan_workspace::Workspace;
use tokio::sync::{broadcast, Semaphore};

/// Counting is serial within a scan. Bound concurrent scans across tenants
/// and leave the initial search rebuild first access to the filesystem.
static SCANS: Semaphore = Semaphore::const_new(2);
const INTEREST: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Work {
    active: Option<Instant>,
    failed: bool,
    generation: u64,
}

pub(crate) struct Jobs {
    work: Arc<Mutex<Work>>,
    events: broadcast::Sender<String>,
    shutdown: Arc<AtomicBool>,
}

impl Jobs {
    pub(crate) fn new(events: broadcast::Sender<String>, shutdown: Arc<AtomicBool>) -> Self {
        Self {
            work: Arc::default(),
            events,
            shutdown,
        }
    }

    /// Polling a visible consumer renews its interest. An explicit new
    /// request can retry a failed scan. A status poll alone never retries.
    pub(crate) fn prepare(&self, workspace: Arc<Workspace>, retry: bool) -> &'static str {
        let mut work = self.work.lock().unwrap();
        if workspace.report_ready() {
            return "ready";
        }
        if work.active.is_some() {
            work.active = Some(Instant::now());
            return "building";
        }
        if work.failed && !retry {
            return "failed";
        }
        work.active = Some(Instant::now());
        work.failed = false;
        let generation = work.generation;
        let shared = self.work.clone();
        let shutdown = self.shutdown.clone();
        let events = self.events.clone();
        tokio::spawn(async move {
            let cancelled = || {
                shutdown.load(Ordering::Relaxed) || {
                    let work = shared.lock().unwrap();
                    work.generation != generation
                        || work.active.is_none_or(|at| at.elapsed() > INTEREST)
                }
            };
            let cancel = Arc::new(AtomicBool::new(false));
            let result = 'run: loop {
                if cancelled() {
                    break None;
                }
                if !workspace.is_reindexing() {
                    if let Ok(permit) = SCANS.try_acquire() {
                        let ws = workspace.clone();
                        let flag = cancel.clone();
                        let mut task = tokio::task::spawn_blocking(move || {
                            let _permit = permit;
                            ws.prepare_report(&flag)
                        });
                        loop {
                            tokio::select! {
                                result = &mut task => break 'run Some(result),
                                _ = tokio::time::sleep(Duration::from_millis(200)) => {
                                    if cancelled() {
                                        cancel.store(true,Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            };
            let mut work = shared.lock().unwrap();
            if work.generation != generation {
                return;
            }
            work.active = None;
            if shutdown.load(Ordering::Relaxed)
                || cancel.load(Ordering::Relaxed)
                || result.is_none()
            {
                return;
            }
            let state = match result {
                Some(Ok(Ok(()))) if workspace.report_ready() => "ready",
                Some(Ok(Err(chan_workspace::ChanError::Cancelled))) => return,
                other => {
                    tracing::warn!(?other, "code report preparation failed");
                    work.failed = true;
                    "failed"
                }
            };
            let _ =
                events.send(serde_json::json!({"type":"report_state", "state":state}).to_string());
        });
        "building"
    }

    pub(crate) fn toggle(&self, enabled: bool) {
        let mut work = self.work.lock().unwrap();
        work.failed = false;
        if !enabled {
            work.generation += 1;
            work.active = None;
        }
        let _ = self.events.send(
            serde_json::json!({
                "type":"report_state", "state": if enabled { "idle" } else { "disabled" }
            })
            .to_string(),
        );
    }
}

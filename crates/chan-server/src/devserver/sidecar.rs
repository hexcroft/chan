//! Per-PTY sidecar parking, startup restoration, single-owner election, and
//! wedged-daemon fallback sweeps for non-systemd devserver backends.
//!
//! Activated ONLY when `DevserverConfig::sidecar` is `Some(...)` AND
//! `NOTIFY_SOCKET` is absent/empty (on Linux systemd, `fdstore` wins). Never
//! engages on foreground `chan devserver run`, standalone `chan serve`, or
//! `chan-desktop` local mode.
//!
//! Lock hierarchy:
//! `HomeWriterGuard` (shared) -> `daemon.lock` (`--service=chan` only) ->
//! `sidecar-owner.lock` (exclusive) -> durable monotonic `controller_epoch`
//! persisted in `sidecar-owner.json` BEFORE taking over or spawning any shim.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use chan_library::terminal_sessions::sidecar_proto::{
    HelloFrame, ShimReady, SpawnSpec, DEFAULT_EXIT_GRACE_SECS, DEFAULT_ORPHAN_TTL_SECS,
};
use chan_library::terminal_sessions::{
    ParkedSessionMeta, SidecarConnection, SidecarExpectedIdentity, SidecarLauncher,
    SidecarSessionImport, SidecarSessionRecord, SidecarSkipKind, SidecarSkippedSession,
    SidecarSpawnRequest,
};
use chan_workspace::daemon_lock::current_boot_id;
use chan_workspace::home_writer_guard::HomeWriterGuard;
use serde::{Deserialize, Serialize};

use super::DevserverState;
use crate::pty_shim::{
    allocate_incarnation_endpoint, connect_and_attach_blocking, default_runtime_dir,
    enumerate_live_endpoints, probe_and_close_endpoint, probe_endpoint_hello, spawn_shim_process,
    try_enumerate_live_endpoints, HelloProbe,
};
use crate::WorkspaceHost;

const MANIFEST_VERSION: u32 = 1;
const OWNER_STATE_VERSION: u32 = 1;
const MANIFEST_DEBOUNCE: Duration = Duration::from_millis(250);
const OWNER_LOCK_WAIT: Duration = Duration::from_secs(5);
const OWNER_LOCK_POLL: Duration = Duration::from_millis(25);
const CLOSE_GRACE_MS: u32 = 1_500;
const DEFAULT_SHIM_RING_BYTES: usize = 2 * 1024 * 1024;

/// Explicit opt-in configuration enabling per-PTY `chan __pty-shim` sidecars
/// for a devserver instance. Only passed by `__devserver-daemon` (when not
/// running from a Linux AppImage) and by `devserver run --sidecar` (rendered
/// in the macOS LaunchAgent plist).
#[derive(Debug, Clone)]
pub struct SidecarConfig {
    /// Executable path invoked as `<exe> __pty-shim`.
    pub exe: PathBuf,
    /// Optional override for the Unix socket directory (used in tests; `None`
    /// resolves via `pty_shim::default_runtime_dir()`).
    pub runtime_dir: Option<PathBuf>,
}

impl SidecarConfig {
    fn resolved_runtime_dir(&self) -> PathBuf {
        self.runtime_dir.clone().unwrap_or_else(default_runtime_dir)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OwnerState {
    version: u32,
    controller_epoch: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SidecarRestartManifest {
    version: u32,
    library_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot_id: Option<String>,
    controller_epoch: u64,
    #[serde(default)]
    sealed: bool,
    /// Durable per-session committed winner (`"{tenant_prefix}\0{session_id}" -> incarnation`)
    /// written before an in-place replacement retires its predecessor.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    committed_incarnations: BTreeMap<String, String>,
    sessions: Vec<SidecarSessionRecord>,
}

fn committed_session_key(tenant_prefix: &str, session_id: &str) -> String {
    format!("{tenant_prefix}\0{session_id}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParkerPhase {
    Disabled,
    Active,
    Sealed,
}

/// Exclusive per-`CHAN_HOME` ownership lock (`$CHAN_HOME/devserver/sidecar-owner.lock`)
/// serializing sidecar controller takeover, continuous manifest writes, and
/// wedged-daemon fallback sweeps.
pub(crate) struct SidecarOwnerLock {
    file: File,
}

impl SidecarOwnerLock {
    fn acquire(lock_path: &Path, timeout: Duration) -> Result<Self> {
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(lock_path)
                .with_context(|| format!("opening {}", lock_path.display()))?
        };
        #[cfg(not(unix))]
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
            .with_context(|| format!("opening {}", lock_path.display()))?;
        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { file }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        bail!(
                            "timed out waiting for sidecar owner lock {} (another devserver still owns sidecars)",
                            lock_path.display()
                        );
                    }
                    std::thread::sleep(
                        OWNER_LOCK_POLL.min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
                Err(std::fs::TryLockError::Error(err)) => {
                    return Err(err).with_context(|| format!("locking {}", lock_path.display()));
                }
            }
        }
    }

    /// Try to acquire an EXISTING `sidecar-owner.lock` WITHOUT creating it
    /// (preserving read-only `HomeWriterGuard` stop exemption and preventing
    /// a `stop` sweep from creating an owner anchor).
    fn try_acquire_existing(lock_path: &Path) -> Result<Option<Self>> {
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(false)
            .open(lock_path);
        let file = match opened {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            #[cfg(unix)]
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                // Unix flock(LOCK_EX) works on a read-only fd, preserving
                // read-only home stop exemption.
                std::fs::File::open(lock_path)
                    .with_context(|| format!("opening {} read-only", lock_path.display()))?
            }
            Err(err) => {
                return Err(err).with_context(|| format!("opening {}", lock_path.display()));
            }
        };
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { file })),
            Err(std::fs::TryLockError::WouldBlock) => bail!(
                "sidecar owner lock {} is held by an active devserver",
                lock_path.display()
            ),
            Err(std::fs::TryLockError::Error(err)) => {
                Err(err).with_context(|| format!("locking {}", lock_path.display()))
            }
        }
    }
}

impl Drop for SidecarOwnerLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn owner_lock_path(chan_home: &Path) -> PathBuf {
    chan_home.join("devserver").join("sidecar-owner.lock")
}

fn owner_state_path(chan_home: &Path) -> PathBuf {
    chan_home.join("devserver").join("sidecar-owner.json")
}

fn manifest_path_in(chan_home: &Path) -> PathBuf {
    chan_home.join("devserver").join("sidecar-restart.json")
}

/// Strictly read the durable `controller_epoch` from `sidecar-owner.json`.
///
/// Only a missing file (`NotFound`) yields `Ok(None)`. Any read error, corrupt
/// JSON, or unsupported `version` fails closed so a damaged owner file can
/// never roll the epoch backwards and cause live shims to reject takeover.
fn read_controller_epoch_strict(state_path: &Path) -> Result<Option<u64>> {
    let bytes = match std::fs::read(state_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("reading {}", state_path.display()));
        }
    };
    let state: OwnerState = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing corrupt owner state {}", state_path.display()))?;
    if state.version != OWNER_STATE_VERSION {
        bail!(
            "unsupported sidecar owner state version {} in {} (expected {OWNER_STATE_VERSION})",
            state.version,
            state_path.display()
        );
    }
    Ok(Some(state.controller_epoch))
}

/// Atomically advance and persist the durable monotonic `controller_epoch`
/// while holding `SidecarOwnerLock`. Seeds the floor from `manifest_floor`
/// (from `sidecar-restart.json` if present) and rejects `u64::MAX` overflow.
fn bump_controller_epoch(
    state_path: &Path,
    manifest_floor: u64,
    _lock: &SidecarOwnerLock,
) -> Result<u64> {
    let prev = read_controller_epoch_strict(state_path)?
        .unwrap_or(0)
        .max(manifest_floor);
    let next = prev.checked_add(1).ok_or_else(|| {
        anyhow::anyhow!(
            "sidecar controller_epoch overflow in {}",
            state_path.display()
        )
    })?;
    let state = OwnerState {
        version: OWNER_STATE_VERSION,
        controller_epoch: next,
    };
    write_json_atomic(state_path, &state)
        .with_context(|| format!("persisting {}", state_path.display()))?;
    Ok(next)
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value).context("serializing sidecar JSON")?;
    crate::atomic_file::write(path, &bytes, Some(0o600))
        .with_context(|| format!("writing {}", path.display()))
}

// ---------------------------------------------------------------------------
// SidecarParker & SidecarLauncher implementation
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CleanupTasksState {
    closed: bool,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

pub(crate) struct ParkerShared {
    host: Arc<WorkspaceHost>,
    library_id: String,
    controller_epoch: u64,
    manifest_path: PathBuf,
    phase: Mutex<ParkerPhase>,
    sealing: AtomicBool,
    was_active_before_shutdown: AtomicBool,
    /// Incarnations confirmed closed/retired locally, excluded immediately
    /// from any manifest write.
    closed_incarnations: Mutex<HashSet<String>>,
    /// Sidecar sessions currently closing/draining whose Exit + process
    /// retirement has not yet been confirmed, preserved in the manifest so a
    /// background write cannot erase lingering shims during a drain wait.
    closing_records: Mutex<HashMap<String, SidecarSessionRecord>>,
    /// Recoverable sidecar records skipped for transient or version-skew
    /// reasons during startup restore, preserved across activation and
    /// subsequent live manifest rewrites so a later boot can still adopt them.
    retained_unresolved: Mutex<Vec<SidecarSessionRecord>>,
    /// Durable per-session committed incarnation markers (`"{prefix}\0{sid}" -> incarnation`).
    committed_incarnations: Mutex<BTreeMap<String, String>>,
    /// Admission flag + active handles held under one mutex so `spawn_cleanup`
    /// cannot spawn after `drain_cleanup_tasks` closes admission.
    cleanup_tasks: Mutex<CleanupTasksState>,
    /// Serializes destructive draining of retained unresolved and closing
    /// sidecar records across standalone HTTP drain and shutdown drain.
    drain_lock: tokio::sync::Mutex<()>,
    /// Immediate rewrite requested (on confirmed session close) vs debounced
    /// metadata rewrite.
    urgent: AtomicBool,
    dirty: tokio::sync::Notify,
}

impl std::fmt::Debug for ParkerShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParkerShared")
            .field("library_id", &self.library_id)
            .field("controller_epoch", &self.controller_epoch)
            .field("manifest_path", &self.manifest_path)
            .finish()
    }
}

/// Result of draining retained unresolved and still-closing sidecar records.
#[derive(Debug, Default)]
pub(crate) struct RetainedDrainOutcome {
    /// Sessions closed from retained unresolved / pending restore records (not
    /// previously counted in `host.drain_terminal_sessions()`).
    pub unresolved_closed: usize,
    /// Retained / pending / closing targets whose retirement could not be
    /// verified within the bounded wait.
    pub unconfirmed: usize,
    /// Shim and child PIDs confirmed retired by this pass so callers can
    /// reconcile them out of `host.drain_terminal_sessions().lingering`.
    pub confirmed_dead_pids: HashSet<u32>,
}

impl ParkerShared {
    fn snapshot_live_records(&self, seal: bool) -> Vec<SidecarSessionRecord> {
        let closed = self
            .closed_incarnations
            .lock()
            .expect("sidecar closed set poisoned")
            .clone();
        let mut records: Vec<SidecarSessionRecord> = self
            .host
            .sidecar_manifest_sessions(seal)
            .into_iter()
            .filter(|rec| !closed.contains(&rec.incarnation))
            .collect();
        let mut seen: HashSet<String> = records.iter().map(|r| r.incarnation.clone()).collect();
        {
            let closing = self
                .closing_records
                .lock()
                .expect("sidecar closing map poisoned");
            for (inc, rec) in closing.iter() {
                if !closed.contains(inc) && seen.insert(inc.clone()) {
                    records.push(rec.clone());
                }
            }
        }
        {
            let unresolved = self
                .retained_unresolved
                .lock()
                .expect("sidecar unresolved vec poisoned");
            for rec in unresolved.iter() {
                if !closed.contains(&rec.incarnation) && seen.insert(rec.incarnation.clone()) {
                    records.push(rec.clone());
                }
            }
        }
        records
    }

    fn retain_unresolved(&self, records: Vec<SidecarSessionRecord>) {
        if records.is_empty() {
            return;
        }
        let mut guard = self
            .retained_unresolved
            .lock()
            .expect("sidecar unresolved vec poisoned");
        for rec in records {
            if !guard
                .iter()
                .any(|existing| existing.incarnation == rec.incarnation)
            {
                guard.push(rec);
            }
        }
    }

    fn write_entries_locked(
        &self,
        phase: &MutexGuard<'_, ParkerPhase>,
        entries: Vec<SidecarSessionRecord>,
        extra_committed: Option<(String, String)>,
    ) -> Result<()> {
        if entries.is_empty() {
            let _ = std::fs::remove_file(&self.manifest_path);
            return Ok(());
        }
        let mut committed = self
            .committed_incarnations
            .lock()
            .expect("sidecar committed map poisoned")
            .clone();
        if let Some((key, inc)) = extra_committed {
            committed.insert(key, inc);
        }
        for rec in &entries {
            committed
                .entry(committed_session_key(
                    &rec.meta.tenant_prefix,
                    &rec.meta.session_id,
                ))
                .or_insert_with(|| rec.incarnation.clone());
        }
        let manifest = SidecarRestartManifest {
            version: MANIFEST_VERSION,
            library_id: self.library_id.clone(),
            boot_id: current_boot_id(),
            controller_epoch: self.controller_epoch,
            sealed: **phase == ParkerPhase::Sealed,
            committed_incarnations: committed,
            sessions: entries,
        };
        write_json_atomic(&self.manifest_path, &manifest)
    }

    fn write_if_active(&self) -> Result<()> {
        if self.sealing.load(Ordering::SeqCst) {
            return Ok(());
        }
        let phase = self.phase.lock().expect("sidecar parker poisoned");
        if *phase != ParkerPhase::Active || self.sealing.load(Ordering::SeqCst) {
            return Ok(());
        }
        let entries = self.snapshot_live_records(false);
        self.write_entries_locked(&phase, entries, None)
    }

    /// Persist a committed session record synchronously whether the parker is
    /// already `Active` or still `Disabled` (the pre-activation window after
    /// `READY` at the bound), merging into any inherited manifest rows while
    /// `Disabled` so a pre-activation replacement never retires an old winner
    /// without durable commit evidence on disk. In-memory `committed_incarnations`
    /// is updated ONLY after the atomic manifest write succeeds.
    fn write_committed_record(&self, record: SidecarSessionRecord) -> Result<()> {
        if self.sealing.load(Ordering::SeqCst) {
            return Ok(());
        }
        let phase = self.phase.lock().expect("sidecar parker poisoned");
        if self.sealing.load(Ordering::SeqCst) || *phase == ParkerPhase::Sealed {
            return Ok(());
        }
        let winner_key = committed_session_key(&record.meta.tenant_prefix, &record.meta.session_id);
        let winner_inc = record.incarnation.clone();
        match *phase {
            ParkerPhase::Active => {
                let entries = self.snapshot_live_records(false);
                self.write_entries_locked(
                    &phase,
                    entries,
                    Some((winner_key.clone(), winner_inc.clone())),
                )?;
            }
            ParkerPhase::Disabled => {
                let mut entries: Vec<SidecarSessionRecord> = match std::fs::read(
                    &self.manifest_path,
                ) {
                    Ok(bytes) => {
                        let manifest: SidecarRestartManifest = serde_json::from_slice(&bytes)
                            .with_context(|| {
                                format!(
                                    "parsing existing sidecar manifest {} before pre-activation commit",
                                    self.manifest_path.display()
                                )
                            })?;
                        if manifest.version == MANIFEST_VERSION
                            && manifest.library_id == self.library_id
                        {
                            manifest.sessions
                        } else {
                            Vec::new()
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!(
                                "reading existing sidecar manifest {} before pre-activation commit",
                                self.manifest_path.display()
                            )
                        });
                    }
                };
                let key = (
                    record.meta.tenant_prefix.clone(),
                    record.meta.session_id.clone(),
                );
                entries.retain(|existing| {
                    (
                        existing.meta.tenant_prefix.as_str(),
                        existing.meta.session_id.as_str(),
                    ) != (key.0.as_str(), key.1.as_str())
                        && existing.incarnation != record.incarnation
                });
                entries.push(record);
                self.write_entries_locked(
                    &phase,
                    entries,
                    Some((winner_key.clone(), winner_inc.clone())),
                )?;
            }
            ParkerPhase::Sealed => return Ok(()),
        }
        self.committed_incarnations
            .lock()
            .expect("sidecar committed map poisoned")
            .insert(winner_key, winner_inc);
        Ok(())
    }

    /// Reserve cleanup admission under the task-list mutex BEFORE spawning so
    /// no cleanup future can start after `drain_cleanup_tasks` closes admission
    /// or outlive `SidecarOwnerLock` release.
    fn spawn_cleanup<F>(&self, rt: &tokio::runtime::Handle, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut guard = self
            .cleanup_tasks
            .lock()
            .expect("sidecar cleanup tasks poisoned");
        if guard.closed {
            return;
        }
        guard.tasks.retain(|h| !h.is_finished());
        guard.tasks.push(rt.spawn(fut));
    }

    async fn drain_cleanup_tasks(&self) {
        // Atomically close admission and take every admitted handle under one
        // lock, then await or abort+join every handle before releasing
        // `SidecarOwnerLock`.
        let tasks = {
            let mut guard = self
                .cleanup_tasks
                .lock()
                .expect("sidecar cleanup tasks poisoned");
            guard.closed = true;
            std::mem::take(&mut guard.tasks)
        };
        for mut task in tasks {
            if tokio::time::timeout(Duration::from_secs(3), &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
    }

    /// Probe and close any retained unresolved or still-closing sidecar records
    /// under a serialized drain lock, verifying process retirement before
    /// removing each record.
    pub(crate) async fn drain_retained_and_closing(&self) -> RetainedDrainOutcome {
        let _drain_guard = self.drain_lock.lock().await;
        let targets: Vec<(SidecarSessionRecord, bool)> = {
            let closed = self
                .closed_incarnations
                .lock()
                .expect("sidecar closed set poisoned")
                .clone();
            let mut out = Vec::new();
            let mut seen = HashSet::new();
            {
                let unresolved = self
                    .retained_unresolved
                    .lock()
                    .expect("sidecar unresolved vec poisoned");
                for rec in unresolved.iter() {
                    if !closed.contains(&rec.incarnation) && seen.insert(rec.incarnation.clone()) {
                        out.push((rec.clone(), true));
                    }
                }
            }
            {
                let closing = self
                    .closing_records
                    .lock()
                    .expect("sidecar closing map poisoned");
                for (inc, rec) in closing.iter() {
                    if !closed.contains(inc) && seen.insert(inc.clone()) {
                        out.push((rec.clone(), false));
                    }
                }
            }
            out
        };
        if targets.is_empty() {
            return RetainedDrainOutcome::default();
        }

        let mut outcome = RetainedDrainOutcome::default();
        let mut confirmed_incarnations: Vec<String> = Vec::new();
        let record_dead_pids = |out: &mut RetainedDrainOutcome, rec: &SidecarSessionRecord| {
            if rec.shim_pid != 0 {
                out.confirmed_dead_pids.insert(rec.shim_pid);
            }
            if let Some(cpid) = rec.meta.child_pid {
                if cpid != 0 {
                    out.confirmed_dead_pids.insert(cpid);
                }
            }
        };
        for (rec, from_unresolved) in targets {
            let already_dead = rec.shim_pid != 0
                && wait_process_retired(
                    rec.shim_pid,
                    rec.shim_creation_time,
                    rec.meta.child_pid,
                    rec.child_creation_time,
                    Duration::ZERO,
                )
                .await;
            if already_dead {
                record_dead_pids(&mut outcome, &rec);
                confirmed_incarnations.push(rec.incarnation);
                continue;
            }
            match probe_and_close_endpoint(
                &rec.endpoint,
                &self.library_id,
                Some(&rec.incarnation),
                CLOSE_GRACE_MS,
            )
            .await
            {
                Ok(Some(_))
                    if rec.shim_pid == 0
                        || wait_process_retired(
                            rec.shim_pid,
                            rec.shim_creation_time,
                            rec.meta.child_pid,
                            rec.child_creation_time,
                            Duration::from_millis(500),
                        )
                        .await =>
                {
                    if from_unresolved {
                        outcome.unresolved_closed += 1;
                    }
                    record_dead_pids(&mut outcome, &rec);
                    confirmed_incarnations.push(rec.incarnation);
                }
                Err(err)
                    if is_definitive_dead_endpoint_error(&err)
                        && (rec.shim_pid == 0
                            || wait_process_retired(
                                rec.shim_pid,
                                rec.shim_creation_time,
                                rec.meta.child_pid,
                                rec.child_creation_time,
                                Duration::from_millis(500),
                            )
                            .await) =>
                {
                    record_dead_pids(&mut outcome, &rec);
                    confirmed_incarnations.push(rec.incarnation);
                }
                _ => {
                    outcome.unconfirmed += 1;
                }
            }
        }

        if !confirmed_incarnations.is_empty() {
            let confirmed_set: HashSet<&str> =
                confirmed_incarnations.iter().map(String::as_str).collect();
            {
                let mut unresolved = self
                    .retained_unresolved
                    .lock()
                    .expect("sidecar unresolved vec poisoned");
                unresolved.retain(|r| !confirmed_set.contains(r.incarnation.as_str()));
            }
            {
                let mut closing = self
                    .closing_records
                    .lock()
                    .expect("sidecar closing map poisoned");
                closing.retain(|inc, _| !confirmed_set.contains(inc.as_str()));
            }
            {
                let mut closed = self
                    .closed_incarnations
                    .lock()
                    .expect("sidecar closed set poisoned");
                for inc in confirmed_incarnations {
                    closed.insert(inc);
                }
            }
            if !self.sealing.load(Ordering::SeqCst) {
                let _ = self.write_if_active();
            }
        }

        outcome
    }
}

#[derive(Debug)]
struct ParkerLauncher {
    library_id: String,
    controller_epoch: u64,
    exe: PathBuf,
    runtime_dir: PathBuf,
    rt_handle: tokio::runtime::Handle,
    shared: Weak<ParkerShared>,
}

impl SidecarLauncher for ParkerLauncher {
    fn library_id(&self) -> &str {
        &self.library_id
    }

    fn controller_epoch(&self) -> u64 {
        self.controller_epoch
    }

    fn spawn_and_attach(&self, req: SidecarSpawnRequest) -> Result<SidecarConnection> {
        let (incarnation, endpoint) = allocate_incarnation_endpoint(&self.runtime_dir)?;
        let spec = SpawnSpec {
            endpoint: endpoint.clone(),
            library_id: self.library_id.clone(),
            tenant_id: req.tenant_id.clone(),
            session_id: req.session_id.clone(),
            incarnation: incarnation.clone(),
            argv: req.argv,
            cwd: req.cwd,
            env: req.env,
            rows: req.size.rows,
            cols: req.size.cols,
            px_w: req.size.pixel_width,
            px_h: req.size.pixel_height,
            ring_bytes: if req.ring_bytes == 0 {
                DEFAULT_SHIM_RING_BYTES
            } else {
                req.ring_bytes
            },
            orphan_ttl_secs: DEFAULT_ORPHAN_TTL_SECS,
            exit_grace_secs: DEFAULT_EXIT_GRACE_SECS,
            initial_meta_json: req.initial_meta_json,
        };
        let ready = spawn_shim_process(&self.exe, &spec)?;
        let (shim_pid, shim_creation_time) = match ready {
            ShimReady::Ok {
                shim_pid,
                shim_creation_time,
                ..
            } => (shim_pid, shim_creation_time),
            ShimReady::Err { message } => {
                bail!("pty-shim failed to spawn PTY: {message}");
            }
        };
        let expected = SidecarExpectedIdentity {
            library_id: self.library_id.clone(),
            tenant_id: Some(req.tenant_id),
            session_id: Some(req.session_id),
            incarnation: Some(incarnation.clone()),
        };
        match connect_and_attach_blocking(
            &self.rt_handle,
            &endpoint,
            &expected,
            self.controller_epoch,
            0,
        ) {
            Ok((mut conn, _hello)) => {
                if conn.shim_pid == 0 {
                    conn.shim_pid = shim_pid;
                }
                if conn.shim_creation_time == 0 {
                    conn.shim_creation_time = shim_creation_time;
                }
                Ok(conn)
            }
            Err(err) => {
                // Tracked cleanup of the newly spawned shim if attach failed so
                // admission is reserved before spawning and finishes before
                // `SidecarOwnerLock` is released.
                if let Some(shared) = self.shared.upgrade() {
                    let ep = endpoint.clone();
                    let lib = self.library_id.clone();
                    let inc = incarnation.clone();
                    shared.spawn_cleanup(&self.rt_handle, async move {
                        let _ =
                            probe_and_close_endpoint(&ep, &lib, Some(&inc), CLOSE_GRACE_MS).await;
                    });
                }
                Err(err)
            }
        }
    }

    fn attach_existing(
        &self,
        endpoint: &str,
        expected: &SidecarExpectedIdentity,
        since_pty_seq: u64,
    ) -> Result<(SidecarConnection, HelloFrame)> {
        connect_and_attach_blocking(
            &self.rt_handle,
            endpoint,
            expected,
            self.controller_epoch,
            since_pty_seq,
        )
    }

    fn on_session_committed(&self, record: SidecarSessionRecord) -> Result<()> {
        let Some(shared) = self.shared.upgrade() else {
            return Ok(());
        };
        shared.write_committed_record(record)
    }

    fn on_session_metadata_changed(&self, _incarnation: &str) {
        if let Some(shared) = self.shared.upgrade() {
            shared.dirty.notify_one();
        }
    }

    fn on_session_closing(&self, record: SidecarSessionRecord) {
        if let Some(shared) = self.shared.upgrade() {
            let closed = shared
                .closed_incarnations
                .lock()
                .expect("sidecar closed set poisoned");
            if !closed.contains(&record.incarnation) {
                shared
                    .closing_records
                    .lock()
                    .expect("sidecar closing map poisoned")
                    .insert(record.incarnation.clone(), record);
            }
        }
    }

    fn on_session_closed(&self, incarnation: &str) {
        if let Some(shared) = self.shared.upgrade() {
            shared
                .closing_records
                .lock()
                .expect("sidecar closing map poisoned")
                .retain(|key, _| key != incarnation);
            shared
                .closed_incarnations
                .lock()
                .expect("sidecar closed set poisoned")
                .insert(incarnation.to_string());
            shared.urgent.store(true, Ordering::Release);
            shared.dirty.notify_one();
        }
    }

    fn close_orphaned_endpoint(&self, endpoint: &str, incarnation: &str) {
        if let Some(shared) = self.shared.upgrade() {
            let ep = endpoint.to_string();
            let lib = self.library_id.clone();
            let inc = incarnation.to_string();
            shared.spawn_cleanup(&self.rt_handle, async move {
                let _ = probe_and_close_endpoint(&ep, &lib, Some(&inc), CLOSE_GRACE_MS).await;
            });
        }
    }
}

/// Owner of per-PTY sidecar parking for one devserver run.
///
/// Holds `SidecarOwnerLock` across startup, serving, and shutdown seal/drain,
/// and releases it in [`stop`](Self::stop) or
/// [`clear_manifest_and_stop`](Self::clear_manifest_and_stop).
pub(crate) struct SidecarParker {
    shared: Arc<ParkerShared>,
    launcher: Arc<dyn SidecarLauncher>,
    writer: tokio::task::JoinHandle<()>,
    owner_lock: Option<SidecarOwnerLock>,
}

impl SidecarParker {
    /// Acquire `sidecar-owner.lock`, advance durable `controller_epoch`, and
    /// install the `SidecarLauncher` on `host` BEFORE the first tenant mount.
    pub(crate) async fn install(
        host: &Arc<WorkspaceHost>,
        library_id: String,
        config: &SidecarConfig,
    ) -> Result<(Self, StartupRestore)> {
        let chan_home = host.library().chan_home();
        let lock_path = owner_lock_path(chan_home);
        let state_path = owner_state_path(chan_home);
        let manifest_path = manifest_path_in(chan_home);
        let runtime_dir = config.resolved_runtime_dir();
        let rt_handle = tokio::runtime::Handle::current();

        let manifest_for_floor = manifest_path.clone();
        let (owner_lock, controller_epoch) = tokio::task::spawn_blocking(move || -> Result<_> {
            let lock = SidecarOwnerLock::acquire(&lock_path, OWNER_LOCK_WAIT)?;
            let manifest_floor = std::fs::read(&manifest_for_floor)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<SidecarRestartManifest>(&bytes).ok())
                .map(|m| m.controller_epoch)
                .unwrap_or(0);
            let epoch = bump_controller_epoch(&state_path, manifest_floor, &lock)?;
            Ok((lock, epoch))
        })
        .await
        .context("joining sidecar owner lock task")??;

        let shared = Arc::new(ParkerShared {
            host: host.clone(),
            library_id: library_id.clone(),
            controller_epoch,
            manifest_path: manifest_path.clone(),
            phase: Mutex::new(ParkerPhase::Disabled),
            sealing: AtomicBool::new(false),
            was_active_before_shutdown: AtomicBool::new(false),
            closed_incarnations: Mutex::new(HashSet::new()),
            closing_records: Mutex::new(HashMap::new()),
            retained_unresolved: Mutex::new(Vec::new()),
            committed_incarnations: Mutex::new(BTreeMap::new()),
            cleanup_tasks: Mutex::new(CleanupTasksState::default()),
            drain_lock: tokio::sync::Mutex::new(()),
            urgent: AtomicBool::new(false),
            dirty: tokio::sync::Notify::new(),
        });
        let launcher: Arc<dyn SidecarLauncher> = Arc::new(ParkerLauncher {
            library_id: library_id.clone(),
            controller_epoch,
            exe: config.exe.clone(),
            runtime_dir: runtime_dir.clone(),
            rt_handle: rt_handle.clone(),
            shared: Arc::downgrade(&shared),
        });
        host.install_terminal_sidecar_launcher(launcher.clone());

        let writer_shared = shared.clone();
        let writer = tokio::spawn(async move {
            loop {
                writer_shared.dirty.notified().await;
                if !writer_shared.urgent.swap(false, Ordering::AcqRel) {
                    tokio::time::sleep(MANIFEST_DEBOUNCE).await;
                    writer_shared.urgent.store(false, Ordering::Release);
                }
                let shared = writer_shared.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(err) = shared.write_if_active() {
                        tracing::warn!(%err, "sidecar manifest rewrite failed");
                    }
                })
                .await;
            }
        });

        let restore = StartupRestore::take(
            manifest_path,
            runtime_dir,
            library_id,
            launcher.clone(),
            shared.clone(),
        )
        .await;
        Ok((
            Self {
                shared,
                launcher,
                writer,
                owner_lock: Some(owner_lock),
            },
            restore,
        ))
    }

    pub(crate) fn shared_handle(&self) -> Arc<ParkerShared> {
        self.shared.clone()
    }

    /// Disabled -> Active after [`StartupRestore::apply`]: writes the full
    /// live sidecar set (adopted + boot-time spawns) to `sidecar-restart.json`.
    pub(crate) fn activate(&self) {
        {
            let mut phase = self.shared.phase.lock().expect("sidecar parker poisoned");
            if *phase == ParkerPhase::Disabled {
                *phase = ParkerPhase::Active;
            }
        }
        if let Err(err) = self.shared.write_if_active() {
            tracing::warn!(%err, "sidecar manifest activation write failed");
        }
    }

    /// Warm restart handover: detach every live sidecar session (sending
    /// `UpdateMeta` + `Detach` and waiting bounded for `DetachAck`) to capture
    /// exact post-detach `pty_seq`, `ring_seq`, `generation`, and
    /// `displayed_replay_b64`, merge any still-closing or retained unresolved
    /// records (marked `meta.sealed = false`), and write the sealed
    /// `sidecar-restart.json` so tenant teardown leaves all preserved shims
    /// alive with zero cursor skew.
    pub(crate) fn seal_flush_detach(&self) -> usize {
        self.shared.sealing.store(true, Ordering::SeqCst);
        let detached = self.shared.host.detach_sidecar_terminal_sessions();
        let count = detached.len();
        {
            let mut phase = self.shared.phase.lock().expect("sidecar parker poisoned");
            if *phase == ParkerPhase::Active {
                *phase = ParkerPhase::Sealed;
                let closed = self
                    .shared
                    .closed_incarnations
                    .lock()
                    .expect("sidecar closed set poisoned")
                    .clone();
                let mut entries: Vec<SidecarSessionRecord> = detached
                    .into_iter()
                    .filter(|rec| !closed.contains(&rec.incarnation))
                    .collect();
                let mut seen: HashSet<String> =
                    entries.iter().map(|r| r.incarnation.clone()).collect();
                {
                    let closing = self
                        .shared
                        .closing_records
                        .lock()
                        .expect("sidecar closing map poisoned");
                    for (inc, rec) in closing.iter() {
                        if !closed.contains(inc) && seen.insert(inc.clone()) {
                            let mut unsealed = rec.clone();
                            unsealed.meta.sealed = false;
                            entries.push(unsealed);
                        }
                    }
                }
                {
                    let unresolved = self
                        .shared
                        .retained_unresolved
                        .lock()
                        .expect("sidecar unresolved vec poisoned");
                    for rec in unresolved.iter() {
                        if !closed.contains(&rec.incarnation)
                            && seen.insert(rec.incarnation.clone())
                        {
                            let mut unsealed = rec.clone();
                            unsealed.meta.sealed = false;
                            entries.push(unsealed);
                        }
                    }
                }
                if let Err(err) = self.shared.write_entries_locked(&phase, entries, None) {
                    tracing::warn!(%err, "final sidecar manifest flush failed; crash-grade restore");
                }
            } else {
                // Early shutdown before activation preserves the inherited manifest.
                *phase = ParkerPhase::Sealed;
            }
        }
        count
    }

    /// Stop background writer, finish any outstanding cleanup closes, and
    /// release `SidecarOwnerLock` so a replacement devserver can take
    /// ownership cleanly.
    pub(crate) async fn stop(mut self) {
        self.writer.abort();
        let _ = self.writer.await;
        self.shared.drain_cleanup_tasks().await;
        let _ = self.launcher;
        drop(self.owner_lock.take());
    }

    /// Fence background manifest rewrites BEFORE destructive shutdown drain
    /// begins so an urgent close rewrite cannot erase `sidecar-restart.json`
    /// while `drain_terminal_sessions_for_shutdown` is still waiting on
    /// lingering shims.
    pub(crate) fn begin_destructive_shutdown(&self) {
        self.shared.sealing.store(true, Ordering::SeqCst);
        let mut phase = self.shared.phase.lock().expect("sidecar parker poisoned");
        if *phase == ParkerPhase::Active {
            self.shared
                .was_active_before_shutdown
                .store(true, Ordering::SeqCst);
        }
        *phase = ParkerPhase::Sealed;
    }

    /// Destructive shutdown (`stop`, `SIGTERM`, Ctrl-C, `--kill-sessions`):
    /// seal against new writes, remove `sidecar-restart.json` ONLY when
    /// `drain_complete` confirmed every live and pending session closed,
    /// finish/cancel cleanup closes, and release `SidecarOwnerLock`.
    pub(crate) async fn clear_manifest_and_stop(mut self, drain_complete: bool) {
        self.shared.sealing.store(true, Ordering::SeqCst);
        {
            let mut phase = self.shared.phase.lock().expect("sidecar parker poisoned");
            *phase = ParkerPhase::Sealed;
            if drain_complete {
                let _ = std::fs::remove_file(&self.shared.manifest_path);
            }
        }
        self.writer.abort();
        let _ = self.writer.await;
        self.shared.drain_cleanup_tasks().await;
        let _ = self.launcher;
        drop(self.owner_lock.take());
    }
}

// ---------------------------------------------------------------------------
// StartupRestore: manifest + live endpoint discovery + same-session winner
// ---------------------------------------------------------------------------

struct PendingCandidate {
    record: SidecarSessionRecord,
    hello: HelloFrame,
    committed_winner: bool,
    from_manifest: bool,
    sealed_manifest: bool,
    since_pty_seq: u64,
}

/// Sidecar sessions discovered at startup and staged for tenant-by-tenant
/// adoption through `StartupCoordinator` (mirroring `fdstore::StartupRestore`).
pub(crate) struct StartupRestore {
    manifest_path: PathBuf,
    library_id: String,
    launcher: Arc<dyn SidecarLauncher>,
    shared: Arc<ParkerShared>,
    pending: Vec<PendingCandidate>,
    skipped: Vec<String>,
    /// ONLY provably dead / identity-mismatched / library-mismatched sessions
    /// eligible for standalone window cleanup. Transiently unreachable or
    /// version-skewed sessions stay in `unresolved_records` so their persisted
    /// standalone windows and manifest entries survive for a subsequent boot.
    skipped_sessions: Vec<SidecarSkippedSession>,
    unresolved_records: Vec<SidecarSessionRecord>,
    unresolved_windows: HashSet<String>,
    /// Confirmed duplicate/unparseable live shims owned by our `library_id`
    /// that must be closed in `apply()`.
    endpoints_to_close: Vec<(String, Option<String>)>,
    /// Whether any live session belonging to our library was skipped for a
    /// transient/version-skew reason and intentionally left detached.
    retained_unresolved: bool,
    remove_stale_manifest: bool,
    restored: usize,
}

impl StartupRestore {
    async fn take(
        manifest_path: PathBuf,
        runtime_dir: PathBuf,
        library_id: String,
        launcher: Arc<dyn SidecarLauncher>,
        shared: Arc<ParkerShared>,
    ) -> Self {
        let local_boot = current_boot_id();
        let mut skipped = Vec::new();
        let mut skipped_sessions = Vec::new();
        let mut unresolved_records = Vec::new();
        let mut unresolved_windows = HashSet::new();
        let mut unresolved_winner_keys: HashSet<(String, String)> = HashSet::new();
        let mut endpoints_to_close: Vec<(String, Option<String>)> = Vec::new();
        let mut retained_unresolved = false;
        let mut remove_stale_manifest = false;

        // 1. Read optional sidecar-restart.json (if matching version & library).
        let raw_manifest = std::fs::read(&manifest_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<SidecarRestartManifest>(&bytes).ok());

        let mut manifest_by_endpoint: HashMap<String, (SidecarSessionRecord, bool)> =
            HashMap::new();
        let mut committed_incarnations: BTreeMap<String, String> = BTreeMap::new();
        if let Some(manifest) = raw_manifest {
            if manifest.version != MANIFEST_VERSION {
                retained_unresolved = true;
                for rec in manifest.sessions {
                    skipped.push(format!(
                        "session {}: unsupported sidecar manifest version {}",
                        rec.meta.session_id, manifest.version
                    ));
                    if let Some(win) = rec.meta.window_id.clone() {
                        unresolved_windows.insert(win);
                    }
                    unresolved_records.push(rec);
                }
            } else if manifest.library_id != library_id {
                for rec in &manifest.sessions {
                    skipped.push(format!(
                        "session {}: sidecar manifest belongs to another library",
                        rec.meta.session_id
                    ));
                    skipped_sessions.push(SidecarSkippedSession::from_record(
                        rec,
                        SidecarSkipKind::Permanent,
                        "sidecar manifest library id mismatch",
                    ));
                }
            } else if boot_ids_conflict(manifest.boot_id.as_deref(), local_boot.as_deref()) {
                for rec in &manifest.sessions {
                    skipped.push(format!(
                        "session {}: sidecar manifest predates host reboot",
                        rec.meta.session_id
                    ));
                    skipped_sessions.push(SidecarSkippedSession::from_record(
                        rec,
                        SidecarSkipKind::Permanent,
                        "sidecar manifest predates host reboot",
                    ));
                }
                remove_stale_manifest = true;
            } else {
                committed_incarnations = manifest.committed_incarnations;
                // Seed ParkerShared with inherited committed winners so any
                // pre-activation manifest write preserves them.
                {
                    let mut guard = shared
                        .committed_incarnations
                        .lock()
                        .expect("sidecar committed map poisoned");
                    for (k, v) in &committed_incarnations {
                        guard.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                }
                for rec in manifest.sessions {
                    if !is_valid_sidecar_endpoint_for_runtime_dir(&rec.endpoint, &runtime_dir) {
                        // Do not probe or unlink an out-of-dir endpoint, but
                        // keep the record and its standalone window unresolved
                        // rather than deleting the window on a runtime-dir
                        // change (for example a changed XDG_RUNTIME_DIR).
                        retained_unresolved = true;
                        skipped.push(format!(
                            "session {}: refusing manifest endpoint outside sidecar runtime directory: {}",
                            rec.meta.session_id, rec.endpoint
                        ));
                        let key = (rec.meta.tenant_prefix.clone(), rec.meta.session_id.clone());
                        if committed_incarnations
                            .get(&committed_session_key(&key.0, &key.1))
                            .is_some_and(|inc| inc == &rec.incarnation)
                        {
                            unresolved_winner_keys.insert(key);
                        }
                        if let Some(win) = rec.meta.window_id.clone() {
                            unresolved_windows.insert(win);
                        }
                        unresolved_records.push(rec);
                        continue;
                    }
                    manifest_by_endpoint.insert(rec.endpoint.clone(), (rec, manifest.sealed));
                }
            }
        }

        // 2. Build union of manifest endpoints + live endpoints in runtime_dir
        //    (covering crash-lagged spawns whose Hello.meta_json is populated).
        let mut all_endpoints: Vec<String> = manifest_by_endpoint.keys().cloned().collect();
        for ep in enumerate_live_endpoints(&runtime_dir) {
            if !manifest_by_endpoint.contains_key(&ep) {
                all_endpoints.push(ep);
            }
        }
        all_endpoints.sort();
        all_endpoints.dedup();

        // 3. Probe each endpoint via Hello (prefix-first) and filter strictly by library_id.
        let mut live_candidates: Vec<PendingCandidate> = Vec::new();
        for endpoint in all_endpoints {
            let manifest_entry = manifest_by_endpoint.remove(&endpoint);
            match probe_endpoint_hello(&endpoint).await {
                Ok(HelloProbe::VersionSkew(prefix)) => {
                    // Never unlink, kill, or delete the standalone window of a
                    // live version-skewed shim: keep it unresolved so a
                    // compatible binary or explicit `devserver stop` can act.
                    if prefix.library_id == library_id {
                        retained_unresolved = true;
                        if let Some((rec, _)) = manifest_entry {
                            let reason = format!(
                                "sidecar protocol version {} is incompatible",
                                prefix.version
                            );
                            skipped.push(format!("session {}: {reason}", rec.meta.session_id));
                            let key = (rec.meta.tenant_prefix.clone(), rec.meta.session_id.clone());
                            if committed_incarnations
                                .get(&committed_session_key(&key.0, &key.1))
                                .is_some_and(|inc| inc == &rec.incarnation)
                            {
                                unresolved_winner_keys.insert(key);
                            }
                            if let Some(win) = rec.meta.window_id.clone() {
                                unresolved_windows.insert(win);
                            }
                            unresolved_records.push(rec);
                        }
                    }
                }
                Ok(HelloProbe::Compatible(hello)) => {
                    if hello.prefix.library_id != library_id {
                        // Belongs to another CHAN_HOME / devserver: never touch!
                        if let Some((rec, _)) = manifest_entry {
                            skipped.push(format!(
                                "session {}: endpoint {} now belongs to another library",
                                rec.meta.session_id, endpoint
                            ));
                            skipped_sessions.push(SidecarSkippedSession::from_record(
                                &rec,
                                SidecarSkipKind::Permanent,
                                "endpoint belongs to another library",
                            ));
                        }
                        continue;
                    }
                    if let Some((mut rec, mut sealed_manifest)) = manifest_entry {
                        let identity_ok = hello.prefix.session_id == rec.meta.session_id
                            && hello.prefix.incarnation == rec.incarnation
                            && (rec.shim_pid == 0 || hello.prefix.shim_pid == rec.shim_pid)
                            && (rec.shim_creation_time == 0
                                || hello.prefix.shim_creation_time == rec.shim_creation_time);
                        if !identity_ok {
                            skipped.push(format!(
                                "session {}: sidecar Hello identity mismatch on {}",
                                rec.meta.session_id, endpoint
                            ));
                            skipped_sessions.push(SidecarSkippedSession::from_record(
                                &rec,
                                SidecarSkipKind::Permanent,
                                "sidecar Hello identity mismatch",
                            ));
                            endpoints_to_close
                                .push((endpoint.clone(), Some(hello.prefix.incarnation.clone())));
                            continue;
                        }
                        let committed_winner = committed_incarnations
                            .get(&committed_session_key(
                                &rec.meta.tenant_prefix,
                                &rec.meta.session_id,
                            ))
                            .is_some_and(|inc| inc == &rec.incarnation);
                        // Do NOT silently clamp a past-tail cursor: if the
                        // persisted cursor lies ahead of the shim's tail, force
                        // unsealed lossy recovery from 0 so the shim never
                        // accepts a bogus checkpoint.
                        let since_pty_seq = if rec.meta.pty_seq > hello.body.pty_seq_tail {
                            sealed_manifest = false;
                            rec.meta.sealed = false;
                            rec.meta.pty_seq = 0;
                            rec.meta.ring_seq = 0;
                            rec.meta.displayed_replay_b64.clear();
                            rec.meta.program_status = None;
                            0
                        } else {
                            rec.meta.pty_seq
                        };
                        rec.shim_pid = hello.prefix.shim_pid;
                        rec.shim_creation_time = hello.prefix.shim_creation_time;
                        rec.child_creation_time = hello.body.child_creation_time;
                        rec.meta.child_pid = hello.body.child_pid;
                        live_candidates.push(PendingCandidate {
                            record: rec,
                            hello,
                            committed_winner,
                            from_manifest: true,
                            sealed_manifest,
                            since_pty_seq,
                        });
                    } else {
                        // Discovered via runtime dir scan (crash-lagged spawn):
                        // reconstruct ParkedSessionMeta from Hello.body.meta_json
                        // and reset cursors/displayed replay consistently to 0
                        // (unsealed lossy recovery) so raw replay is never
                        // double-counted on top of a stale ring offset.
                        let parsed_meta =
                            serde_json::from_str::<ParkedSessionMeta>(&hello.body.meta_json)
                                .ok()
                                .filter(|meta| {
                                    meta.session_id == hello.prefix.session_id
                                        && meta.window_id.is_some()
                                        && !meta.tenant_prefix.is_empty()
                                });
                        match parsed_meta {
                            Some(mut meta) => {
                                meta.child_pid = hello.body.child_pid;
                                meta.pty_seq = 0;
                                meta.ring_seq = 0;
                                meta.displayed_replay_b64.clear();
                                meta.program_status = None;
                                meta.sealed = false;
                                let committed_winner = committed_incarnations
                                    .get(&committed_session_key(
                                        &meta.tenant_prefix,
                                        &meta.session_id,
                                    ))
                                    .is_some_and(|inc| inc == &hello.prefix.incarnation);
                                let rec = SidecarSessionRecord {
                                    incarnation: hello.prefix.incarnation.clone(),
                                    endpoint: endpoint.clone(),
                                    shim_pid: hello.prefix.shim_pid,
                                    shim_creation_time: hello.prefix.shim_creation_time,
                                    child_creation_time: hello.body.child_creation_time,
                                    committed_at_ms: 0,
                                    meta,
                                };
                                live_candidates.push(PendingCandidate {
                                    record: rec,
                                    hello,
                                    committed_winner,
                                    from_manifest: false,
                                    sealed_manifest: false,
                                    since_pty_seq: 0,
                                });
                            }
                            None => {
                                endpoints_to_close.push((
                                    endpoint.clone(),
                                    Some(hello.prefix.incarnation.clone()),
                                ));
                            }
                        }
                    }
                }
                Err(err) => {
                    let confirmed_dead = is_definitive_dead_endpoint_error(&err);
                    #[cfg(unix)]
                    if manifest_entry.is_some()
                        && is_definitive_dead_unix_socket_error(&err)
                        && is_owned_socket_under_runtime_dir(&endpoint, &runtime_dir)
                    {
                        let _ = std::fs::remove_file(&endpoint);
                    }
                    if let Some((rec, _)) = manifest_entry {
                        let reason = format!("sidecar unreachable at {endpoint}: {err}");
                        skipped.push(format!("session {}: {reason}", rec.meta.session_id));
                        if confirmed_dead {
                            skipped_sessions.push(SidecarSkippedSession::from_record(
                                &rec,
                                SidecarSkipKind::Permanent,
                                reason,
                            ));
                        } else {
                            // Transient probe error (for example timeout): keep
                            // record and standalone window unresolved instead
                            // of deleting them.
                            retained_unresolved = true;
                            let key = (rec.meta.tenant_prefix.clone(), rec.meta.session_id.clone());
                            if committed_incarnations
                                .get(&committed_session_key(&key.0, &key.1))
                                .is_some_and(|inc| inc == &rec.incarnation)
                            {
                                unresolved_winner_keys.insert(key);
                            }
                            if let Some(win) = rec.meta.window_id.clone() {
                                unresolved_windows.insert(win);
                            }
                            unresolved_records.push(rec);
                        }
                    }
                }
            }
        }

        // 4. Same-session replacement winner rule: never promote an uncommitted
        //    loser while its durably committed winner is transiently unresolved;
        //    otherwise keep ONE deterministic winner (durable committed marker
        //    first) and close every loser immediately.
        let mut eligible = Vec::with_capacity(live_candidates.len());
        for cand in live_candidates {
            let key = (
                cand.record.meta.tenant_prefix.clone(),
                cand.record.meta.session_id.clone(),
            );
            if !cand.committed_winner && unresolved_winner_keys.contains(&key) {
                retained_unresolved = true;
                if let Some(win) = cand.record.meta.window_id.clone() {
                    unresolved_windows.insert(win);
                }
                unresolved_records.push(cand.record);
            } else {
                eligible.push(cand);
            }
        }
        let (winners, losers) = select_same_session_winners(eligible);
        for loser in losers {
            let _ = probe_and_close_endpoint(
                &loser.record.endpoint,
                &library_id,
                Some(&loser.hello.prefix.incarnation),
                CLOSE_GRACE_MS,
            )
            .await;
        }

        Self {
            manifest_path,
            library_id,
            launcher,
            shared,
            pending: winners,
            skipped,
            skipped_sessions,
            unresolved_records,
            unresolved_windows,
            endpoints_to_close,
            retained_unresolved,
            remove_stale_manifest,
            restored: 0,
        }
    }

    pub(crate) fn session_prefixes(&self) -> HashSet<String> {
        self.pending
            .iter()
            .map(|item| item.record.meta.tenant_prefix.clone())
            .collect()
    }

    /// Transfer every still-pending and unresolved record into
    /// `ParkerShared::retained_unresolved` BEFORE awaiting any `Close`, close
    /// extra non-record endpoints, and run one serialized
    /// `drain_retained_and_closing()` pass so unconfirmed records remain
    /// retained across early HTTP drain, warm seal, or subsequent shutdown.
    pub(crate) async fn close_all_pending(mut self) -> RetainedDrainOutcome {
        {
            let closed = self
                .shared
                .closed_incarnations
                .lock()
                .expect("sidecar closed set poisoned")
                .clone();
            let mut retained = self
                .shared
                .retained_unresolved
                .lock()
                .expect("sidecar unresolved vec poisoned");
            let mut seen: HashSet<String> =
                retained.iter().map(|r| r.incarnation.clone()).collect();
            for item in std::mem::take(&mut self.pending) {
                let mut rec = item.record;
                rec.shim_pid = item.hello.prefix.shim_pid;
                rec.shim_creation_time = item.hello.prefix.shim_creation_time;
                rec.meta.child_pid = item.hello.body.child_pid;
                rec.child_creation_time = item.hello.body.child_creation_time;
                if !closed.contains(&rec.incarnation) && seen.insert(rec.incarnation.clone()) {
                    retained.push(rec);
                }
            }
            for rec in std::mem::take(&mut self.unresolved_records) {
                if !closed.contains(&rec.incarnation) && seen.insert(rec.incarnation.clone()) {
                    retained.push(rec);
                }
            }
        }

        let mut extra_closed = 0usize;
        let mut extra_unconfirmed = 0usize;
        let extra = std::mem::take(&mut self.endpoints_to_close);
        for (endpoint, inc) in extra {
            match probe_and_close_endpoint(
                &endpoint,
                &self.library_id,
                inc.as_deref(),
                CLOSE_GRACE_MS,
            )
            .await
            {
                Ok(Some(_)) => extra_closed += 1,
                Err(err) if is_definitive_dead_endpoint_error(&err) => {}
                _ => extra_unconfirmed += 1,
            }
        }

        let mut out = self.shared.drain_retained_and_closing().await;
        out.unresolved_closed += extra_closed;
        out.unconfirmed += extra_unconfirmed;
        out
    }

    /// Restore pending sidecar sessions belonging to `prefix` right after that
    /// tenant mounts (mirroring `fdstore::StartupRestore::apply_prefix`).
    pub(crate) fn apply_prefix(&mut self, state: &DevserverState, prefix: &str) {
        if self.library_id != state.library_id {
            return;
        }
        let (named, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|item| item.record.meta.tenant_prefix == prefix);
        self.pending = rest;
        if named.is_empty() {
            return;
        }
        self.attach_and_restore(state, named);
    }

    /// Final startup apply once all startup mounts have settled (or late_apply
    /// after READY at the bound): restores any remaining pending sessions,
    /// closes confirmed duplicate/orphan shims asynchronously without blocking
    /// the calling executor, cleans up standalone terminal windows ONLY for
    /// provably dead sessions with no live/pending/unresolved sibling, hands
    /// unresolved records to `ParkerShared` so `activate()` and later writes
    /// retain them, and removes the manifest only when no unresolved live
    /// shims were retained.
    pub(crate) async fn apply(mut self, state: &DevserverState) {
        if self.pending.is_empty()
            && self.skipped.is_empty()
            && self.skipped_sessions.is_empty()
            && self.unresolved_records.is_empty()
            && self.endpoints_to_close.is_empty()
            && !self.remove_stale_manifest
            && self.restored == 0
        {
            return;
        }
        let remaining = std::mem::take(&mut self.pending);
        if !remaining.is_empty() {
            if self.library_id == state.library_id {
                self.attach_and_restore(state, remaining);
            } else {
                for item in remaining {
                    self.skipped.push(format!(
                        "session {}: sidecar library id mismatch",
                        item.record.meta.session_id
                    ));
                    self.skipped_sessions
                        .push(SidecarSkippedSession::from_record(
                            &item.record,
                            SidecarSkipKind::Permanent,
                            "sidecar library id mismatch",
                        ));
                }
            }
        }

        // Close confirmed identity-mismatched/corrupt-metadata live shims
        // owned by this library directly on the async runtime (never blocking
        // a current_thread executor with thread::join + Handle::block_on).
        if !self.endpoints_to_close.is_empty() {
            let endpoints = std::mem::take(&mut self.endpoints_to_close);
            for (endpoint, inc) in endpoints {
                let _ = probe_and_close_endpoint(
                    &endpoint,
                    &self.library_id,
                    inc.as_deref(),
                    CLOSE_GRACE_MS,
                )
                .await;
            }
        }

        // Preserve any standalone window that still has a pending OR
        // transiently unresolved record so a failed first attach never deletes
        // a recoverable single-tab standalone window.
        let mut preserved_windows: HashSet<String> = self
            .pending
            .iter()
            .filter_map(|item| item.record.meta.window_id.clone())
            .collect();
        preserved_windows.extend(self.unresolved_windows.iter().cloned());
        self.skipped.extend(
            state
                .host
                .cleanup_skipped_sidecar_sessions(&self.skipped_sessions, &preserved_windows),
        );

        let has_unresolved = self.retained_unresolved || !self.unresolved_records.is_empty();
        if !self.unresolved_records.is_empty() {
            self.shared
                .retain_unresolved(std::mem::take(&mut self.unresolved_records));
        }

        if (self.restored == 0 && !has_unresolved) || self.remove_stale_manifest {
            let _ = std::fs::remove_file(&self.manifest_path);
        }
        if self.restored > 0 || !self.skipped.is_empty() {
            eprintln!(
                "chan devserver: pty sidecar restore: restored {}, skipped {}",
                self.restored,
                self.skipped.len()
            );
            for reason in self.skipped.iter().take(8) {
                eprintln!("chan devserver: pty sidecar skipped: {reason}");
            }
            if self.skipped.len() > 8 {
                eprintln!(
                    "chan devserver: pty sidecar skipped: {} more",
                    self.skipped.len() - 8
                );
            }
        }
    }

    fn attach_and_restore(&mut self, state: &DevserverState, batch: Vec<PendingCandidate>) {
        let mut imports = Vec::with_capacity(batch.len());
        let mut records_by_incarnation: HashMap<String, SidecarSessionRecord> = HashMap::new();
        for item in batch {
            let expected = SidecarExpectedIdentity {
                library_id: self.library_id.clone(),
                tenant_id: Some(item.hello.prefix.tenant_id.clone()),
                session_id: Some(item.hello.prefix.session_id.clone()),
                incarnation: Some(item.hello.prefix.incarnation.clone()),
            };
            match self.launcher.attach_existing(
                &item.record.endpoint,
                &expected,
                item.since_pty_seq,
            ) {
                Ok((connection, hello)) => {
                    records_by_incarnation
                        .insert(item.record.incarnation.clone(), item.record.clone());
                    imports.push(SidecarSessionImport {
                        record: item.record,
                        connection,
                        hello,
                        sealed_manifest: item.sealed_manifest,
                    });
                }
                Err(err) => {
                    // Keep the live shim, its manifest record, and its
                    // standalone window unresolved rather than deleting them
                    // on a transient attach failure or version skew.
                    self.retained_unresolved = true;
                    let reason =
                        format!("attaching sidecar {} failed: {err}", item.record.endpoint);
                    self.skipped
                        .push(format!("session {}: {reason}", item.record.meta.session_id));
                    if let Some(win) = item.record.meta.window_id.clone() {
                        self.unresolved_windows.insert(win);
                    }
                    self.unresolved_records.push(item.record);
                }
            }
        }
        if imports.is_empty() {
            return;
        }
        let report = state.host.restore_sidecar_terminal_sessions(imports);
        self.restored += report.restored;
        self.skipped.extend(report.skipped);
        for skipped in report.skipped_sessions {
            match skipped.kind {
                SidecarSkipKind::Permanent => {
                    self.skipped_sessions.push(skipped);
                }
                SidecarSkipKind::Transient => {
                    self.retained_unresolved = true;
                    if let Some(win) = skipped.window_id.clone() {
                        self.unresolved_windows.insert(win);
                    }
                    if let Some(rec) = records_by_incarnation.get(&skipped.incarnation).cloned() {
                        self.unresolved_records.push(rec);
                    }
                }
            }
        }
    }
}

fn boot_ids_conflict(recorded: Option<&str>, current: Option<&str>) -> bool {
    match (recorded, current) {
        (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => a != b,
        _ => false,
    }
}

/// Only treat a definitive `ConnectionRefused` (`ECONNREFUSED`) on a verified
/// same-UID Unix socket as a dead stale socket node safe to unlink; never
/// unlink on transient timeouts, permission denials, or UID mismatch refusals.
#[cfg(unix)]
fn is_definitive_dead_unix_socket_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::ConnectionRefused)
    })
}

/// Cross-platform check for a definitively absent or dead sidecar endpoint
/// (`ConnectionRefused` or `NotFound`) during stop sweep so transient probe
/// timeouts keep the manifest intact.
fn is_definitive_dead_endpoint_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| {
                matches!(
                    io_err.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                )
            })
    })
}

/// Validate that an endpoint path read from `sidecar-restart.json` resides in
/// the expected sidecar socket directory (Unix) or `\\.\pipe\chan-pty-*`
/// namespace (Windows) before probing or connecting to it.
fn is_valid_sidecar_endpoint_for_runtime_dir(endpoint: &str, runtime_dir: &Path) -> bool {
    #[cfg(unix)]
    {
        let path = Path::new(endpoint);
        let Some(parent) = path.parent() else {
            return false;
        };
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        if !name.starts_with("chan-pty-") || !name.ends_with(".sock") {
            return false;
        }
        let fallback = chan_shell::control_socket_fallback_dir_at(Path::new("/tmp"));
        parent == runtime_dir || parent == fallback.as_path()
    }
    #[cfg(windows)]
    {
        let _ = runtime_dir;
        const PREFIX: &str = r"\\.\pipe\chan-pty-";
        endpoint
            .strip_prefix(PREFIX)
            .is_some_and(|rest| !rest.is_empty() && !rest.contains('\\') && !rest.contains('/'))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (endpoint, runtime_dir);
        false
    }
}

/// Confirm via `symlink_metadata` that `endpoint` is a real Unix socket owned
/// by the current effective UID and located directly inside `runtime_dir` or
/// the per-UID fallback socket directory before unlinking a dead node.
#[cfg(unix)]
fn is_owned_socket_under_runtime_dir(endpoint: &str, runtime_dir: &Path) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let path = Path::new(endpoint);
    let Some(parent) = path.parent() else {
        return false;
    };
    let fallback = chan_shell::control_socket_fallback_dir_at(Path::new("/tmp"));
    let under_allowed_dir = parent == runtime_dir || parent == fallback.as_path();
    if !under_allowed_dir {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    meta.file_type().is_socket() && meta.uid() == rustix::process::geteuid().as_raw()
}

/// Deterministic winner key for two live incarnations sharing the same
/// `(tenant_prefix, session_id)` after an abrupt crash mid-replacement:
/// durable committed incarnation marker first, then manifest presence, then
/// highest `committed_at_ms`, then highest `shim_creation_time`, then
/// lexicographically highest `incarnation`.
fn winner_rank(candidate: &PendingCandidate) -> (bool, bool, u64, u64, &str) {
    (
        candidate.committed_winner,
        candidate.from_manifest,
        candidate.record.committed_at_ms,
        candidate.record.shim_creation_time,
        candidate.record.incarnation.as_str(),
    )
}

fn select_same_session_winners(
    candidates: Vec<PendingCandidate>,
) -> (Vec<PendingCandidate>, Vec<PendingCandidate>) {
    let mut by_key: HashMap<(String, String), Vec<PendingCandidate>> = HashMap::new();
    for candidate in candidates {
        let key = (
            candidate.record.meta.tenant_prefix.clone(),
            candidate.record.meta.session_id.clone(),
        );
        by_key.entry(key).or_default().push(candidate);
    }
    let mut winners = Vec::new();
    let mut losers = Vec::new();
    for (_, mut group) in by_key {
        if group.len() == 1 {
            winners.push(group.pop().expect("non-empty group"));
            continue;
        }
        group.sort_by(|a, b| winner_rank(a).cmp(&winner_rank(b)));
        let winner = group.pop().expect("non-empty group");
        winners.push(winner);
        losers.extend(group);
    }
    (winners, losers)
}

// ---------------------------------------------------------------------------
// Wedged-daemon / server-absent `stop` fallback sweep
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct MinimalDevserverConfig {
    #[serde(default)]
    library_id: String,
}

fn read_library_id_for_sweep(chan_home: &Path) -> Option<String> {
    let manifest_path = manifest_path_in(chan_home);
    if let Some(id) = std::fs::read(&manifest_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<SidecarRestartManifest>(&bytes).ok())
        .map(|m| m.library_id)
        .filter(|id| !id.is_empty())
    {
        return Some(id);
    }
    let cfg_path = chan_home.join("devserver").join("config.json");
    std::fs::read(&cfg_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<MinimalDevserverConfig>(&bytes).ok())
        .map(|c| c.library_id)
        .filter(|id| !id.is_empty())
}

/// Best-effort read of the current sidecar controller epoch from
/// `sidecar-owner.json` so CLI `stop` can fence its post-stop fallback sweep
/// against a newer devserver taking ownership in between.
pub fn read_sidecar_owner_epoch(chan_home: &Path) -> Option<u64> {
    let state_path = owner_state_path(chan_home);
    match read_controller_epoch_strict(&state_path) {
        Ok(Some(epoch)) if epoch > 0 => Some(epoch),
        _ => None,
    }
}

/// Bounded poll verifying that both shim and child processes actually retired
/// after receiving `Exit` (never treating an `Exit` frame alone as death while
/// either process still lingers).
async fn wait_process_retired(
    shim_pid: u32,
    shim_ctime: u64,
    child_pid: Option<u32>,
    child_ctime: u64,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let shim_gone = shim_pid == 0
            || chan_workspace::daemon_lock::process_exit_confirmed(shim_pid, shim_ctime);
        let child_gone = child_pid.is_none_or(|pid| {
            chan_workspace::daemon_lock::process_exit_confirmed(pid, child_ctime)
        });
        if shim_gone && child_gone {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(
            Duration::from_millis(25).min(deadline.saturating_duration_since(Instant::now())),
        )
        .await;
    }
}

/// Sweep orphaned live sidecars belonging to `chan_home` during `chan devserver
/// stop` (or `--kill-sessions`) when the devserver process is absent or wedged.
///
/// Safety invariants:
/// - Follows the lock order `HomeWriterGuard` (best-effort for writable homes)
///   -> existing `sidecar-owner.lock` (never created; returns 0 if absent so
///   an emerging first owner can never race a lockless sweep, and fails if an
///   active devserver holds ownership).
/// - When `expected_epoch` is `Some(epoch)`, refuses to sweep if the durable
///   controller epoch has already advanced (meaning a newer devserver took
///   ownership after `stop` began).
/// - Re-verifies frozen `HelloPrefix.library_id == library_id` (and peer
///   UID/SID) on every endpoint before sending frozen `Close`.
/// - Only removes `sidecar-restart.json` when the home is writable and every
///   live or transiently unreachable manifest sidecar owned by `library_id`
///   confirmed `Exit` (or was definitively gone).
pub async fn sweep_orphaned_sidecars_for_stop(
    chan_home: &Path,
    runtime_dir_override: Option<&Path>,
    expected_epoch: Option<u64>,
) -> Result<usize> {
    let lock_path = owner_lock_path(chan_home);
    let state_path = owner_state_path(chan_home);
    let manifest_path = manifest_path_in(chan_home);

    // Hold any existing HomeWriterGuard WITHOUT creating `devserver/` or
    // `instance.lock` on an absent or incompatible home (never inverting lock
    // order). When compatible, `home_writer` is `Some`; on an incompatible
    // home, we still sweep live shims under the existing flock and skip
    // removing `sidecar-restart.json`.
    let home_writer = HomeWriterGuard::try_acquire_shared_existing_in(chan_home).ok();
    let Some(_owner_guard) = SidecarOwnerLock::try_acquire_existing(&lock_path)? else {
        return Ok(0);
    };
    let epoch_before = read_controller_epoch_strict(&state_path)?;
    if let Some(expected) = expected_epoch {
        if epoch_before != Some(expected) {
            bail!(
                "a newer devserver took sidecar ownership before stop sweep \
                 (expected epoch {expected}, found {epoch_before:?})"
            );
        }
    }

    let Some(library_id) = read_library_id_for_sweep(chan_home) else {
        return Ok(0);
    };
    let runtime_dir = runtime_dir_override
        .map(Path::to_path_buf)
        .unwrap_or_else(default_runtime_dir);

    let mut unconfirmed: Vec<String> = Vec::new();
    let mut manifest_records: HashMap<String, SidecarSessionRecord> = HashMap::new();
    match std::fs::read(&manifest_path) {
        Ok(bytes) => match serde_json::from_slice::<SidecarRestartManifest>(&bytes) {
            Ok(m) if m.library_id == library_id => {
                for rec in m.sessions {
                    if is_valid_sidecar_endpoint_for_runtime_dir(&rec.endpoint, &runtime_dir) {
                        manifest_records.insert(rec.endpoint.clone(), rec);
                    } else if rec.shim_pid != 0
                        && !wait_process_retired(
                            rec.shim_pid,
                            rec.shim_creation_time,
                            rec.meta.child_pid,
                            rec.child_creation_time,
                            Duration::ZERO,
                        )
                        .await
                    {
                        unconfirmed.push(format!(
                            "{} (outside runtime dir; shim pid {} still running)",
                            rec.endpoint, rec.shim_pid
                        ));
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                unconfirmed.push(format!(
                    "could not parse {}: {err}",
                    manifest_path.display()
                ));
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            unconfirmed.push(format!("could not read {}: {err}", manifest_path.display()));
        }
    }
    let mut endpoints: Vec<String> = manifest_records.keys().cloned().collect();
    match try_enumerate_live_endpoints(&runtime_dir) {
        Ok(live_eps) => endpoints.extend(live_eps),
        Err(err) => {
            unconfirmed.push(format!("endpoint enumeration failed: {err}"));
        }
    }
    endpoints.sort();
    endpoints.dedup();

    let mut closed = 0usize;
    for endpoint in endpoints {
        if read_controller_epoch_strict(&state_path)? != epoch_before {
            bail!("a new devserver took sidecar ownership during stop sweep");
        }
        let manifest_rec = manifest_records.get(&endpoint);
        let target_ids = match probe_endpoint_hello(&endpoint).await {
            Ok(HelloProbe::Compatible(hello)) if hello.prefix.library_id == library_id => Some((
                hello.prefix.shim_pid,
                hello.prefix.shim_creation_time,
                hello.body.child_pid,
                hello.body.child_creation_time,
            )),
            Ok(HelloProbe::VersionSkew(prefix)) if prefix.library_id == library_id => Some((
                prefix.shim_pid,
                prefix.shim_creation_time,
                manifest_rec.and_then(|r| r.meta.child_pid),
                manifest_rec.map_or(0, |r| r.child_creation_time),
            )),
            Ok(_) => None,
            Err(err) => {
                if let Some(rec) = manifest_rec {
                    if is_definitive_dead_endpoint_error(&err) {
                        if rec.shim_pid != 0
                            && !wait_process_retired(
                                rec.shim_pid,
                                rec.shim_creation_time,
                                rec.meta.child_pid,
                                rec.child_creation_time,
                                Duration::from_millis(500),
                            )
                            .await
                        {
                            unconfirmed.push(format!(
                                "{endpoint} (endpoint absent but shim pid {} still running)",
                                rec.shim_pid
                            ));
                        }
                    } else {
                        unconfirmed.push(format!("{endpoint} (probe failed: {err})"));
                    }
                }
                None
            }
        };
        let Some((shim_pid, shim_ctime, child_pid, child_ctime)) = target_ids else {
            continue;
        };
        match probe_and_close_endpoint(&endpoint, &library_id, None, CLOSE_GRACE_MS).await {
            Ok(Some(_exit))
                if wait_process_retired(
                    shim_pid,
                    shim_ctime,
                    child_pid,
                    child_ctime,
                    Duration::from_millis(500),
                )
                .await =>
            {
                closed += 1;
            }
            Ok(Some(_exit)) => {
                unconfirmed.push(format!(
                    "{endpoint} (shim pid {shim_pid} still running after Exit)"
                ));
            }
            Ok(None) => {
                unconfirmed.push(format!(
                    "{endpoint} (shim pid {shim_pid} did not confirm Exit)"
                ));
            }
            Err(err) if is_definitive_dead_endpoint_error(&err) => {
                if wait_process_retired(
                    shim_pid,
                    shim_ctime,
                    child_pid,
                    child_ctime,
                    Duration::from_millis(500),
                )
                .await
                {
                    closed += 1;
                } else {
                    unconfirmed.push(format!(
                        "{endpoint} (endpoint vanished but shim pid {shim_pid} still running)"
                    ));
                }
            }
            Err(err) => {
                unconfirmed.push(format!("{endpoint} (shim pid {shim_pid}: {err})"));
            }
        }
    }

    if !unconfirmed.is_empty() {
        bail!(
            "{} orphaned sidecar terminal(s) could not be confirmed stopped: {}",
            unconfirmed.len(),
            unconfirmed.join(", ")
        );
    }

    if home_writer.is_some() {
        let _ = std::fs::remove_file(&manifest_path);
    }
    Ok(closed)
}

/// Result of scanning for live detached `__pty-shim` sidecar processes under
/// a `CHAN_HOME` (used by Windows self-update and `chan upgrade` before
/// replacing `chan.exe` / `chan-desktop.exe`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveSidecarScan {
    /// Confirmed or indeterminate live shim PIDs belonging to this `CHAN_HOME`.
    pub pids: Vec<u32>,
    /// Populated whenever the scan could not verify every live endpoint or
    /// read persisted sidecar metadata (for example a manifest-free shim timed
    /// out or failed handshake after bounded retries, or a present manifest
    /// could not be parsed). Callers guarding an in-place binary upgrade must
    /// refuse installation while this is `Some`.
    pub incomplete_reason: Option<String>,
}

const LIVE_SHIM_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const LIVE_SHIM_PROBE_ATTEMPTS: usize = 2;
const LIVE_SHIM_PROBE_RETRY_DELAY: Duration = Duration::from_millis(150);

/// Scan for live `__pty-shim` processes belonging to `chan_home` (from
/// `sidecar-restart.json` plus any live endpoints discovered in the runtime
/// namespace whose authenticated `Hello` matches this home's `library_id`).
///
/// Distinguishes a verified clean scan from an incomplete scan (timed-out or
/// unprobeable manifest-free endpoint, unreadable manifest, or worker failure)
/// so Windows desktop self-update and `chan upgrade` never treat an
/// unavailable responder as absent.
pub fn scan_live_sidecar_shims(chan_home: &Path) -> LiveSidecarScan {
    scan_live_sidecar_shims_in(
        chan_home,
        None,
        LIVE_SHIM_PROBE_TIMEOUT,
        LIVE_SHIM_PROBE_ATTEMPTS,
    )
}

fn scan_live_sidecar_shims_in(
    chan_home: &Path,
    runtime_dir_override: Option<&Path>,
    probe_timeout: Duration,
    probe_attempts: usize,
) -> LiveSidecarScan {
    let manifest_path = manifest_path_in(chan_home);
    let cfg_path = chan_home.join("devserver").join("config.json");
    let mut pids: Vec<u32> = Vec::new();
    let mut seen_endpoints: HashSet<String> = HashSet::new();
    let mut incomplete_reason: Option<String> = None;

    let manifest_opt = match std::fs::read(&manifest_path) {
        Ok(bytes) => match serde_json::from_slice::<SidecarRestartManifest>(&bytes) {
            Ok(m) => Some(m),
            Err(err) => {
                incomplete_reason = Some(format!(
                    "could not parse {}: {err}",
                    manifest_path.display()
                ));
                None
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            incomplete_reason = Some(format!("could not read {}: {err}", manifest_path.display()));
            None
        }
    };

    let library_id = manifest_opt
        .as_ref()
        .map(|m| m.library_id.clone())
        .filter(|id| !id.is_empty())
        .or_else(|| read_library_id_for_sweep(chan_home));

    let Some(library_id) = library_id else {
        if incomplete_reason.is_none() && (manifest_path.exists() || cfg_path.exists()) {
            incomplete_reason = Some(format!(
                "could not read devserver library_id under {}",
                chan_home.display()
            ));
        }
        return LiveSidecarScan {
            pids,
            incomplete_reason,
        };
    };

    if let Some(manifest) = manifest_opt.filter(|m| m.library_id == library_id) {
        for rec in manifest.sessions {
            seen_endpoints.insert(rec.endpoint);
            if rec.shim_pid != 0
                && !chan_workspace::daemon_lock::process_exit_confirmed(
                    rec.shim_pid,
                    rec.shim_creation_time,
                )
            {
                pids.push(rec.shim_pid);
            }
        }
    }

    let runtime_dir = runtime_dir_override
        .map(Path::to_path_buf)
        .unwrap_or_else(default_runtime_dir);
    let extra_endpoints: Vec<String> = match try_enumerate_live_endpoints(&runtime_dir) {
        Ok(eps) => eps
            .into_iter()
            .filter(|ep| !seen_endpoints.contains(ep))
            .collect(),
        Err(err) => {
            if incomplete_reason.is_none() {
                incomplete_reason =
                    Some(format!("could not enumerate live sidecar endpoints: {err}"));
            }
            Vec::new()
        }
    };
    if !extra_endpoints.is_empty() {
        let expected_lib = library_id;
        let attempts = probe_attempts.max(1);
        let probe_res = std::thread::Builder::new()
            .name("chan-sidecar-pid-probe".into())
            .spawn(
                move || -> std::result::Result<(Vec<u32>, Option<String>), String> {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|err| format!("failed to build sidecar probe runtime: {err}"))?;
                    Ok(rt.block_on(async move {
                        let mut found = Vec::new();
                        let mut first_incomplete: Option<String> = None;
                        for endpoint in extra_endpoints {
                            let mut settled = false;
                            let mut last_err: Option<String> = None;
                            for attempt in 0..attempts {
                                match tokio::time::timeout(
                                    probe_timeout,
                                    probe_endpoint_hello(&endpoint),
                                )
                                .await
                                {
                                    Ok(Ok(probe)) => {
                                        let prefix = match probe {
                                            HelloProbe::Compatible(hello) => hello.prefix,
                                            HelloProbe::VersionSkew(prefix) => prefix,
                                        };
                                        if prefix.library_id == expected_lib
                                            && prefix.shim_pid != 0
                                            && !chan_workspace::daemon_lock::process_exit_confirmed(
                                                prefix.shim_pid,
                                                prefix.shim_creation_time,
                                            )
                                        {
                                            found.push(prefix.shim_pid);
                                        }
                                        settled = true;
                                        break;
                                    }
                                    Ok(Err(err)) if is_definitive_dead_endpoint_error(&err) => {
                                        settled = true;
                                        break;
                                    }
                                    Ok(Err(err)) => {
                                        last_err = Some(err.to_string());
                                    }
                                    Err(_) => {
                                        last_err = Some(format!(
                                            "timed out after {}ms waiting for Hello",
                                            probe_timeout.as_millis()
                                        ));
                                    }
                                }
                                if attempt + 1 < attempts {
                                    tokio::time::sleep(LIVE_SHIM_PROBE_RETRY_DELAY).await;
                                }
                            }
                            if !settled && first_incomplete.is_none() {
                                first_incomplete = Some(format!(
                                    "could not verify live sidecar endpoint {endpoint}: {}",
                                    last_err.unwrap_or_else(|| "probe failed".into())
                                ));
                            }
                        }
                        (found, first_incomplete)
                    }))
                },
            );
        match probe_res {
            Ok(handle) => match handle.join() {
                Ok(Ok((found, probe_incomplete))) => {
                    pids.extend(found);
                    if incomplete_reason.is_none() {
                        incomplete_reason = probe_incomplete;
                    }
                }
                Ok(Err(err)) => {
                    if incomplete_reason.is_none() {
                        incomplete_reason = Some(err);
                    }
                }
                Err(_) => {
                    if incomplete_reason.is_none() {
                        incomplete_reason = Some("sidecar probe worker panicked".into());
                    }
                }
            },
            Err(err) => {
                if incomplete_reason.is_none() {
                    incomplete_reason =
                        Some(format!("failed to spawn sidecar probe worker: {err}"));
                }
            }
        }
    }

    pids.sort_unstable();
    pids.dedup();
    LiveSidecarScan {
        pids,
        incomplete_reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chan_library::terminal_sessions::sidecar_proto::{HelloBody, HelloPrefix};
    use chan_library::terminal_sessions::StoredPtySize;

    fn sample_candidate(
        session_id: &str,
        incarnation: &str,
        committed_winner: bool,
        from_manifest: bool,
        committed_at_ms: u64,
        shim_creation_time: u64,
    ) -> PendingCandidate {
        let meta = ParkedSessionMeta {
            tenant_prefix: "/api/terminal".into(),
            session_id: session_id.into(),
            tab_name: None,
            tab_group: None,
            spawn_name: None,
            spawn_group: None,
            window_id: Some("w1".into()),
            pane_id: None,
            side: None,
            tab_id: None,
            cwd: None,
            command: None,
            env: Default::default(),
            profile: None,
            mcp_env: false,
            child_pid: Some(100),
            size: StoredPtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
            pty_seq: 10,
            ring_seq: 10,
            generation: 1,
            alt_screen: false,
            private_modes: vec![],
            program_status: None,
            displayed_replay_b64: String::new(),
            sealed: false,
        };
        let record = SidecarSessionRecord {
            incarnation: incarnation.into(),
            endpoint: format!("/tmp/chan-pty-{incarnation}.sock"),
            shim_pid: 42,
            shim_creation_time,
            child_creation_time: 100,
            committed_at_ms,
            meta,
        };
        let hello = HelloFrame {
            prefix: HelloPrefix {
                version: 1,
                library_id: "lib-test".into(),
                tenant_id: "tenant".into(),
                session_id: session_id.into(),
                incarnation: incarnation.into(),
                shim_pid: 42,
                shim_creation_time,
            },
            body: HelloBody {
                child_pid: Some(100),
                child_creation_time: 100,
                rows: 24,
                cols: 80,
                px_w: 0,
                px_h: 0,
                exited: None,
                pty_seq_head: 0,
                pty_seq_tail: 10,
                fg_pgrp: None,
                echo: None,
                alt_screen: false,
                private_modes: vec![],
                vt_tail: vec![],
                meta_json: String::new(),
            },
        };
        PendingCandidate {
            record,
            hello,
            committed_winner,
            from_manifest,
            sealed_manifest: false,
            since_pty_seq: 0,
        }
    }

    #[test]
    fn same_session_winner_prefers_committed_marker_then_manifest_then_commit_time() {
        let a = sample_candidate("s1", "0000000000000001", false, true, 1000, 500);
        let b = sample_candidate("s1", "0000000000000002", true, true, 1000, 400);
        let c = sample_candidate("s1", "0000000000000003", false, false, 9999, 999);
        let (winners, losers) = select_same_session_winners(vec![a, b, c]);
        assert_eq!(winners.len(), 1);
        assert_eq!(winners[0].record.incarnation, "0000000000000002");
        assert_eq!(losers.len(), 2);
    }

    #[test]
    fn owner_lock_refuses_second_holder_and_corrupt_or_overflow_state_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = owner_lock_path(dir.path());
        assert!(!lock_path.exists());

        // Probing a missing lock file must NOT create it.
        let probe = SidecarOwnerLock::try_acquire_existing(&lock_path).unwrap();
        assert!(probe.is_none());
        assert!(!lock_path.exists());

        // Acquiring creates and holds exclusively; existing probe refuses.
        let holder = SidecarOwnerLock::acquire(&lock_path, Duration::from_millis(50)).unwrap();
        let err = SidecarOwnerLock::try_acquire_existing(&lock_path)
            .err()
            .expect("held lock must refuse sweep");
        assert!(err.to_string().contains("held by an active devserver"));

        // Durable monotonic epoch bumps under lock and respects manifest floor.
        let state_path = owner_state_path(dir.path());
        assert_eq!(bump_controller_epoch(&state_path, 0, &holder).unwrap(), 1);
        assert_eq!(bump_controller_epoch(&state_path, 5, &holder).unwrap(), 6);

        // Corrupt JSON, unknown version, and u64::MAX overflow must fail closed
        // without overwriting the existing state file.
        std::fs::write(&state_path, b"{not valid json").unwrap();
        assert!(bump_controller_epoch(&state_path, 0, &holder).is_err());

        let future = OwnerState {
            version: 99,
            controller_epoch: 10,
        };
        write_json_atomic(&state_path, &future).unwrap();
        assert!(bump_controller_epoch(&state_path, 0, &holder).is_err());

        let maxed = OwnerState {
            version: OWNER_STATE_VERSION,
            controller_epoch: u64::MAX,
        };
        write_json_atomic(&state_path, &maxed).unwrap();
        assert!(bump_controller_epoch(&state_path, 0, &holder).is_err());

        drop(holder);
        // Once released, existing probe acquires cleanly.
        let sweep_guard = SidecarOwnerLock::try_acquire_existing(&lock_path)
            .unwrap()
            .expect("existing released lock");
        drop(sweep_guard);
    }

    #[cfg(unix)]
    #[test]
    fn dead_socket_error_check_only_matches_connection_refused() {
        let refused: anyhow::Error =
            std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused").into();
        assert!(is_definitive_dead_unix_socket_error(
            &refused.context("connecting to sidecar socket")
        ));

        let timed_out: anyhow::Error =
            std::io::Error::new(std::io::ErrorKind::TimedOut, "timeout").into();
        assert!(!is_definitive_dead_unix_socket_error(
            &timed_out.context("timed out reading Hello")
        ));

        let perm: anyhow::Error =
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied").into();
        assert!(!is_definitive_dead_unix_socket_error(&perm));

        let uid_mismatch = anyhow::anyhow!("refusing sidecar socket owned by uid 0");
        assert!(!is_definitive_dead_unix_socket_error(&uid_mismatch));
    }

    #[tokio::test]
    async fn stop_sweep_refuses_when_owner_epoch_advanced() {
        let dir = tempfile::tempdir().unwrap();
        let rt = tempfile::tempdir().unwrap();
        let lock_path = owner_lock_path(dir.path());
        let state_path = owner_state_path(dir.path());
        let manifest_path = manifest_path_in(dir.path());

        let holder = SidecarOwnerLock::acquire(&lock_path, Duration::from_millis(50)).unwrap();
        assert_eq!(bump_controller_epoch(&state_path, 0, &holder).unwrap(), 1);
        assert_eq!(bump_controller_epoch(&state_path, 0, &holder).unwrap(), 2);
        std::fs::write(&manifest_path, b"{}").unwrap();
        drop(holder);

        let err = sweep_orphaned_sidecars_for_stop(dir.path(), Some(rt.path()), Some(1))
            .await
            .expect_err("advanced owner epoch must fence stale stop sweep");
        assert!(err.to_string().contains("expected epoch 1"));
        assert!(
            manifest_path.exists(),
            "fenced stop sweep must not delete newer generation manifest"
        );
    }

    static SCAN_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn live_sidecar_shim_pids_reports_live_manifest_shims_and_skips_dead_or_foreign() {
        let _scan_guard = SCAN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let rt = tempfile::tempdir().unwrap();
        let manifest_path = manifest_path_in(dir.path());
        std::fs::create_dir_all(manifest_path.parent().unwrap()).unwrap();

        let my_pid = std::process::id();
        let my_ct = chan_workspace::daemon_lock::process_creation_time(my_pid).unwrap_or(0);
        let mut live_cand = sample_candidate("s-live", "0000000000000011", true, true, 1, my_ct);
        live_cand.record.shim_pid = my_pid;
        live_cand.record.shim_creation_time = my_ct;

        // Spawn and reap a short-lived child so its PID is provably dead on
        // every OS (Unix treats PIDs > i32::MAX as indeterminate rather than
        // dead).
        #[cfg(windows)]
        let mut dead_child = std::process::Command::new("cmd.exe")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let mut dead_child = std::process::Command::new("sh")
            .args(["-c", "true"])
            .spawn()
            .unwrap();
        let dead_pid = dead_child.id();
        let _ = dead_child.wait().unwrap();

        let mut stale_cand = sample_candidate("s-stale", "0000000000000022", true, true, 1, 1);
        stale_cand.record.shim_pid = dead_pid;
        stale_cand.record.shim_creation_time = 1;

        let mut sessions = vec![live_cand.record, stale_cand.record];
        if my_ct != 0 {
            let mut reused_cand = sample_candidate(
                "s-reused",
                "0000000000000033",
                true,
                true,
                1,
                my_ct.wrapping_add(1),
            );
            reused_cand.record.shim_pid = my_pid;
            reused_cand.record.shim_creation_time = my_ct.wrapping_add(1);
            sessions.push(reused_cand.record);
        }

        let manifest = SidecarRestartManifest {
            version: MANIFEST_VERSION,
            library_id: "lib-test".into(),
            boot_id: None,
            controller_epoch: 1,
            sealed: false,
            committed_incarnations: BTreeMap::new(),
            sessions,
        };
        write_json_atomic(&manifest_path, &manifest).unwrap();

        let scan =
            scan_live_sidecar_shims_in(dir.path(), Some(rt.path()), Duration::from_millis(300), 1);
        assert_eq!(scan.incomplete_reason, None);
        assert_eq!(scan.pids, vec![my_pid]);
    }

    #[test]
    fn scan_live_sidecar_shims_reports_incomplete_on_delayed_manifest_free_endpoint() {
        let _scan_guard = SCAN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use chan_library::terminal_sessions::sidecar_proto::{
            write_frame_async, SidecarFrame, SIDECAR_PROTOCOL_VERSION,
        };

        let dir = tempfile::tempdir().unwrap();
        let rt_dir = tempfile::tempdir().unwrap();
        let devserver_dir = dir.path().join("devserver");
        std::fs::create_dir_all(&devserver_dir).unwrap();
        let lib_id = format!("lib-scan-{:016x}", rand::random::<u64>());
        std::fs::write(
            devserver_dir.join("config.json"),
            serde_json::json!({ "library_id": lib_id }).to_string(),
        )
        .unwrap();

        let (inc, endpoint) = allocate_incarnation_endpoint(rt_dir.path()).unwrap();
        let my_pid = std::process::id();
        let my_ct = chan_workspace::daemon_lock::process_creation_time(my_pid).unwrap_or(0);

        // 1. A manifest-free responder that stalls beyond the probe timeout
        //    must mark the scan incomplete rather than reporting absent.
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let ep_stall = endpoint.clone();
        let stall_server = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                #[cfg(unix)]
                {
                    let listener = tokio::net::UnixListener::bind(&ep_stall).unwrap();
                    let _ = ready_tx.send(());
                    let mut held = Vec::new();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < deadline {
                        if stop_rx.try_recv().is_ok() {
                            break;
                        }
                        if let Ok(Ok((stream, _))) =
                            tokio::time::timeout(Duration::from_millis(25), listener.accept()).await
                        {
                            held.push(stream);
                        }
                    }
                    drop(held);
                    let _ = std::fs::remove_file(&ep_stall);
                }
                #[cfg(windows)]
                {
                    use tokio::net::windows::named_pipe::ServerOptions;
                    let mut opts = ServerOptions::new();
                    opts.first_pipe_instance(true).reject_remote_clients(true);
                    let mut next = chan_winpipe::create_owner_only(&opts, &ep_stall).unwrap();
                    let _ = ready_tx.send(());
                    let mut held = Vec::new();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < deadline {
                        if stop_rx.try_recv().is_ok() {
                            break;
                        }
                        if let Ok(Ok(())) =
                            tokio::time::timeout(Duration::from_millis(25), next.connect()).await
                        {
                            let mut next_opts = ServerOptions::new();
                            next_opts
                                .first_pipe_instance(false)
                                .reject_remote_clients(true);
                            let standby =
                                chan_winpipe::create_owner_only(&next_opts, &ep_stall).unwrap();
                            let connected = std::mem::replace(&mut next, standby);
                            held.push(connected);
                        }
                    }
                    drop(held);
                }
            });
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let stalled = scan_live_sidecar_shims_in(
            dir.path(),
            Some(rt_dir.path()),
            Duration::from_millis(120),
            2,
        );
        let _ = stop_tx.send(());
        stall_server.join().unwrap();
        assert!(
            stalled.incomplete_reason.is_some(),
            "stalled manifest-free endpoint must report incomplete_reason: {stalled:?}"
        );

        // 2. A manifest-free responder that fails the first probe and answers
        //    Hello on the bounded retry must recover cleanly and report its PID.
        let (inc2, endpoint2) = allocate_incarnation_endpoint(rt_dir.path()).unwrap();
        let (ready2_tx, ready2_rx) = std::sync::mpsc::channel::<()>();
        let ep_retry = endpoint2.clone();
        let lib_for_hello = lib_id.clone();
        let retry_server = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let hello = HelloFrame {
                    prefix: HelloPrefix {
                        version: SIDECAR_PROTOCOL_VERSION,
                        library_id: lib_for_hello,
                        tenant_id: "/api/terminal".into(),
                        session_id: "sid-retry".into(),
                        incarnation: inc2,
                        shim_pid: my_pid,
                        shim_creation_time: my_ct,
                    },
                    body: HelloBody {
                        child_pid: Some(my_pid),
                        child_creation_time: my_ct,
                        rows: 24,
                        cols: 80,
                        px_w: 0,
                        px_h: 0,
                        exited: None,
                        pty_seq_head: 0,
                        pty_seq_tail: 0,
                        fg_pgrp: None,
                        echo: None,
                        alt_screen: false,
                        private_modes: vec![],
                        vt_tail: vec![],
                        meta_json: String::new(),
                    },
                };
                #[cfg(unix)]
                {
                    let listener = tokio::net::UnixListener::bind(&ep_retry).unwrap();
                    let _ = ready2_tx.send(());
                    // Attempt 1: accept and drop immediately without Hello.
                    if let Ok(Ok((first, _))) =
                        tokio::time::timeout(Duration::from_secs(3), listener.accept()).await
                    {
                        drop(first);
                    }
                    // Attempt 2: answer Hello cleanly.
                    if let Ok(Ok((mut second, _))) =
                        tokio::time::timeout(Duration::from_secs(3), listener.accept()).await
                    {
                        let _ =
                            write_frame_async(&mut second, &SidecarFrame::Hello(Box::new(hello)))
                                .await;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    let _ = std::fs::remove_file(&ep_retry);
                }
                #[cfg(windows)]
                {
                    use tokio::net::windows::named_pipe::ServerOptions;
                    let mut opts = ServerOptions::new();
                    opts.first_pipe_instance(true).reject_remote_clients(true);
                    let first = chan_winpipe::create_owner_only(&opts, &ep_retry).unwrap();
                    let mut standby_opts = ServerOptions::new();
                    standby_opts
                        .first_pipe_instance(false)
                        .reject_remote_clients(true);
                    let mut second =
                        chan_winpipe::create_owner_only(&standby_opts, &ep_retry).unwrap();
                    let _ = ready2_tx.send(());
                    // Attempt 1: accept and disconnect without Hello.
                    if tokio::time::timeout(Duration::from_secs(3), first.connect())
                        .await
                        .is_ok_and(|r| r.is_ok())
                    {
                        let _ = first.disconnect();
                    }
                    drop(first);
                    // Attempt 2: accept and write Hello cleanly.
                    if tokio::time::timeout(Duration::from_secs(3), second.connect())
                        .await
                        .is_ok_and(|r| r.is_ok())
                    {
                        let _ =
                            write_frame_async(&mut second, &SidecarFrame::Hello(Box::new(hello)))
                                .await;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            });
        });
        let _ = inc;
        ready2_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let retried = scan_live_sidecar_shims_in(
            dir.path(),
            Some(rt_dir.path()),
            Duration::from_millis(500),
            2,
        );
        retry_server.join().unwrap();
        assert_eq!(retried.incomplete_reason, None);
        assert_eq!(retried.pids, vec![my_pid]);
    }

    struct DummyBuilder;

    #[async_trait::async_trait]
    impl chan_library::TenantBuilder for DummyBuilder {
        async fn build_workspace(
            &self,
            _library: chan_workspace::Library,
            _workspace: Arc<chan_workspace::Workspace>,
            _config: &chan_library::ServeConfig,
            _desktop: chan_library::desktop_window_ops::DesktopBridge,
            _unserve: chan_library::UnserveMode,
            _control_identity: Option<String>,
        ) -> Result<chan_library::TenantArtifacts, chan_library::Error> {
            unreachable!("unit test never mounts a workspace")
        }

        async fn build_terminal(
            &self,
            _library: chan_workspace::Library,
            _config: &chan_library::ServeConfig,
            _desktop: chan_library::desktop_window_ops::DesktopBridge,
            _unserve: chan_library::UnserveMode,
            _options: chan_library::TerminalTenantOptions,
            _control_identity: Option<String>,
        ) -> Result<chan_library::TenantArtifacts, chan_library::Error> {
            unreachable!("unit test never mounts a terminal tenant")
        }
    }

    fn test_host_and_shared(home: &std::path::Path) -> (Arc<WorkspaceHost>, Arc<ParkerShared>) {
        let library = chan_workspace::Library::open_at(home.join("config.toml")).unwrap();
        let host = Arc::new(WorkspaceHost::new(library, Arc::new(DummyBuilder)));
        let shared = Arc::new(ParkerShared {
            library_id: "lib-test".into(),
            controller_epoch: 1,
            manifest_path: manifest_path_in(home),
            host: host.clone(),
            phase: Mutex::new(ParkerPhase::Disabled),
            sealing: AtomicBool::new(false),
            was_active_before_shutdown: AtomicBool::new(false),
            closed_incarnations: Mutex::new(HashSet::new()),
            closing_records: Mutex::new(HashMap::new()),
            retained_unresolved: Mutex::new(Vec::new()),
            committed_incarnations: Mutex::new(BTreeMap::new()),
            cleanup_tasks: Mutex::new(CleanupTasksState::default()),
            drain_lock: tokio::sync::Mutex::new(()),
            urgent: AtomicBool::new(false),
            dirty: tokio::sync::Notify::new(),
        });
        (host, shared)
    }

    #[tokio::test]
    async fn stop_sweep_against_absent_or_incompatible_home_creates_no_files() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = tempfile::tempdir().unwrap();

        let absent = tmp.path().join("absent-home");
        let closed = sweep_orphaned_sidecars_for_stop(&absent, Some(rt.path()), None)
            .await
            .expect("sweep on absent home should succeed");
        assert_eq!(closed, 0);
        assert!(!absent.exists());
        assert!(!absent.join("devserver").exists());

        let newer = tmp.path().join("newer-home");
        std::fs::create_dir_all(newer.join("devserver")).unwrap();
        std::fs::write(
            newer.join("devserver/writer-version.json"),
            r#"{"schema":1,"min_writer_version":99}"#,
        )
        .unwrap();
        let closed = sweep_orphaned_sidecars_for_stop(&newer, Some(rt.path()), None)
            .await
            .expect("sweep on incompatible home without owner lock should succeed");
        assert_eq!(closed, 0);
        assert!(
            !newer.join("devserver/instance.lock").exists(),
            "sweep must not create instance.lock on incompatible home"
        );
        assert!(
            !owner_lock_path(&newer).exists(),
            "sweep must not create sidecar-owner.lock"
        );
    }

    #[tokio::test]
    async fn drain_cleanup_tasks_aborts_timed_out_task_and_refuses_late_admission() {
        let tmp = tempfile::tempdir().unwrap();
        let (_host, shared) = test_host_and_shared(tmp.path());
        let rt = tokio::runtime::Handle::current();

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        shared.spawn_cleanup(&rt, async move {
            let _guard = DropFlag(flag);
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        tokio::task::yield_now().await;

        let started = Instant::now();
        shared.drain_cleanup_tasks().await;
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "cleanup drain should abort within bounded timeout"
        );
        assert!(
            cancelled.load(Ordering::SeqCst),
            "timed-out cleanup task must be aborted and joined before returning"
        );

        // Late admission after close must never even spawn onto the runtime.
        let late_started = Arc::new(AtomicBool::new(false));
        let flag2 = late_started.clone();
        shared.spawn_cleanup(&rt, async move {
            flag2.store(true, Ordering::SeqCst);
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !late_started.load(Ordering::SeqCst),
            "late cleanup task admitted after drain must never start"
        );
    }

    #[test]
    fn disabled_commit_propagates_corrupt_manifest_without_polluting_winners() {
        let tmp = tempfile::tempdir().unwrap();
        let (_host, shared) = test_host_and_shared(tmp.path());
        std::fs::create_dir_all(shared.manifest_path.parent().unwrap()).unwrap();
        std::fs::write(&shared.manifest_path, b"{not valid json").unwrap();

        let cand = sample_candidate("s-bad", "0000000000000055", true, true, 10, 1);
        let err = shared
            .write_committed_record(cand.record)
            .expect_err("corrupt existing manifest must fail pre-activation commit");
        assert!(err
            .to_string()
            .contains("parsing existing sidecar manifest"));
        assert!(
            shared.committed_incarnations.lock().unwrap().is_empty(),
            "failed manifest write must not mutate in-memory committed_incarnations"
        );
    }

    #[tokio::test]
    async fn warm_seal_preserves_unresolved_and_closing_rows_unsealed() {
        let tmp = tempfile::tempdir().unwrap();
        let (_host, shared) = test_host_and_shared(tmp.path());
        *shared.phase.lock().unwrap() = ParkerPhase::Active;

        let mut unres = sample_candidate("s-unres", "0000000000000061", true, true, 10, 1);
        unres.record.meta.sealed = true;
        shared.retain_unresolved(vec![unres.record.clone()]);

        let mut closing = sample_candidate("s-close", "0000000000000062", true, true, 11, 1);
        closing.record.meta.sealed = true;
        shared
            .closing_records
            .lock()
            .unwrap()
            .insert(closing.record.incarnation.clone(), closing.record.clone());

        let retired = sample_candidate("s-done", "0000000000000063", true, true, 12, 1);
        shared
            .closing_records
            .lock()
            .unwrap()
            .insert(retired.record.incarnation.clone(), retired.record.clone());
        shared
            .closed_incarnations
            .lock()
            .unwrap()
            .insert(retired.record.incarnation.clone());

        let parker = SidecarParker {
            shared: shared.clone(),
            launcher: Arc::new(ParkerLauncher {
                library_id: "lib-test".into(),
                controller_epoch: 1,
                exe: PathBuf::from("chan"),
                runtime_dir: tmp.path().to_path_buf(),
                rt_handle: tokio::runtime::Handle::current(),
                shared: Arc::downgrade(&shared),
            }),
            writer: tokio::spawn(async {}),
            owner_lock: None,
        };
        let _ = parker.seal_flush_detach();
        parker.writer.abort();

        let bytes = std::fs::read(&shared.manifest_path).expect("sealed manifest written");
        let manifest: SidecarRestartManifest = serde_json::from_slice(&bytes).unwrap();
        assert!(manifest.sealed);
        let by_inc: HashMap<&str, &SidecarSessionRecord> = manifest
            .sessions
            .iter()
            .map(|r| (r.incarnation.as_str(), r))
            .collect();
        assert!(by_inc.contains_key("0000000000000061"));
        assert!(by_inc.contains_key("0000000000000062"));
        assert!(!by_inc.contains_key("0000000000000063"));
        assert!(
            !by_inc["0000000000000061"].meta.sealed && !by_inc["0000000000000062"].meta.sealed,
            "undetached unresolved/closing records must be marked meta.sealed = false"
        );
    }

    #[test]
    fn destructive_shutdown_preserves_closing_record_until_confirmed_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let (_host, shared) = test_host_and_shared(tmp.path());
        *shared.phase.lock().unwrap() = ParkerPhase::Active;

        let cand = sample_candidate("s-linger", "0000000000000044", true, true, 10, 1);
        shared
            .closing_records
            .lock()
            .unwrap()
            .insert(cand.record.incarnation.clone(), cand.record.clone());

        // Active manifest write must preserve the still-closing session record.
        shared.write_if_active().unwrap();
        let raw = std::fs::read(&shared.manifest_path).unwrap();
        let parsed: SidecarRestartManifest = serde_json::from_slice(&raw).unwrap();
        assert_eq!(parsed.sessions.len(), 1);
        assert_eq!(parsed.sessions[0].incarnation, "0000000000000044");

        // Fencing destructive shutdown prevents a subsequent urgent write from
        // erasing the manifest while drain waits for retirement.
        shared.sealing.store(true, Ordering::SeqCst);
        *shared.phase.lock().unwrap() = ParkerPhase::Sealed;
        shared.closing_records.lock().unwrap().clear();
        shared.write_if_active().unwrap();
        assert!(
            shared.manifest_path.exists(),
            "fenced destructive shutdown must not erase manifest prematurely"
        );
    }

    #[test]
    fn pre_activation_commit_persists_winner_while_disabled_and_retains_unresolved() {
        let tmp = tempfile::tempdir().unwrap();
        let (_host, shared) = test_host_and_shared(tmp.path());
        std::fs::create_dir_all(shared.manifest_path.parent().unwrap()).unwrap();

        let old_rec = sample_candidate("s1", "0000000000000001", true, true, 100, 1).record;
        let other_rec = sample_candidate("s2", "0000000000000009", true, true, 100, 1).record;
        let mut initial_committed = BTreeMap::new();
        initial_committed.insert(
            committed_session_key(&old_rec.meta.tenant_prefix, &old_rec.meta.session_id),
            old_rec.incarnation.clone(),
        );
        let initial = SidecarRestartManifest {
            version: MANIFEST_VERSION,
            library_id: "lib-test".into(),
            boot_id: current_boot_id(),
            controller_epoch: 1,
            sealed: false,
            committed_incarnations: initial_committed,
            sessions: vec![old_rec, other_rec.clone()],
        };
        write_json_atomic(&shared.manifest_path, &initial).unwrap();

        // While Disabled (pre-activation window), committing replacement s1
        // must durably replace old s1 while keeping unrelated s2 intact.
        let new_rec = sample_candidate("s1", "0000000000000002", true, true, 200, 2).record;
        shared.committed_incarnations.lock().unwrap().insert(
            committed_session_key(&new_rec.meta.tenant_prefix, &new_rec.meta.session_id),
            new_rec.incarnation.clone(),
        );
        shared.write_committed_record(new_rec.clone()).unwrap();

        let on_disk: SidecarRestartManifest =
            serde_json::from_slice(&std::fs::read(&shared.manifest_path).unwrap()).unwrap();
        let incarnations: Vec<&str> = on_disk
            .sessions
            .iter()
            .map(|r| r.incarnation.as_str())
            .collect();
        assert!(incarnations.contains(&"0000000000000002"));
        assert!(incarnations.contains(&"0000000000000009"));
        assert!(!incarnations.contains(&"0000000000000001"));
        assert_eq!(
            on_disk
                .committed_incarnations
                .get(&committed_session_key(&new_rec.meta.tenant_prefix, "s1"))
                .map(String::as_str),
            Some("0000000000000002")
        );

        // Retaining an unresolved record keeps it on disk across activation
        // even when no live registry sessions exist yet.
        shared
            .retained_unresolved
            .lock()
            .unwrap()
            .push(other_rec.clone());
        *shared.phase.lock().unwrap() = ParkerPhase::Active;
        shared.write_if_active().unwrap();
        let after_activate: SidecarRestartManifest =
            serde_json::from_slice(&std::fs::read(&shared.manifest_path).unwrap()).unwrap();
        assert_eq!(after_activate.sessions.len(), 1);
        assert_eq!(after_activate.sessions[0].incarnation, "0000000000000009");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn past_tail_cursor_forces_lossy_recovery_and_unresolved_winner_blocks_loser() {
        use tokio::net::UnixListener;

        let dir = tempfile::Builder::new()
            .prefix("chan-sc-t-")
            .tempdir_in("/tmp")
            .unwrap();
        let rt_dir = dir.path().join("rt");
        std::fs::create_dir_all(&rt_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&rt_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join("devserver")).unwrap();
        let (_host, shared) = test_host_and_shared(&home);
        let launcher: Arc<dyn SidecarLauncher> = Arc::new(ParkerLauncher {
            library_id: "lib-test".into(),
            controller_epoch: 2,
            exe: PathBuf::from("/bin/true"),
            runtime_dir: rt_dir.clone(),
            rt_handle: tokio::runtime::Handle::current(),
            shared: Arc::downgrade(&shared),
        });

        // 1. Live mock shim for s-past reporting pty_seq_tail = 10 while the
        //    manifest claims pty_seq = 99 (past tail).
        let ep_past = rt_dir.join("chan-pty-00000000000000aa.sock");
        let past_listener = UnixListener::bind(&ep_past).unwrap();
        let mut past_cand = sample_candidate("s-past", "00000000000000aa", true, true, 10, 0);
        past_cand.record.endpoint = ep_past.to_string_lossy().into_owned();
        past_cand.record.shim_pid = 0;
        past_cand.record.shim_creation_time = 0;
        past_cand.record.meta.pty_seq = 99;
        past_cand.record.meta.ring_seq = 99;
        past_cand.record.meta.displayed_replay_b64 = "QUJD".into();
        past_cand.record.meta.sealed = true;
        past_cand.hello.prefix.shim_pid = 0;
        past_cand.hello.prefix.shim_creation_time = 0;
        past_cand.hello.body.pty_seq_tail = 10;
        let past_hello = past_cand.hello.clone();
        let past_srv = tokio::spawn(async move {
            if let Ok((mut s, _)) = past_listener.accept().await {
                let _ = chan_library::terminal_sessions::sidecar_proto::write_frame_async(
                    &mut s,
                    &chan_library::terminal_sessions::sidecar_proto::SidecarFrame::Hello(Box::new(
                        past_hello,
                    )),
                )
                .await;
            }
        });

        // 2. Unresponsive mock shim for committed winner s-race (accepts TCP/Unix
        //    but never writes Hello, causing a transient probe timeout), while
        //    a live uncommitted loser for the same session responds cleanly.
        let ep_win = rt_dir.join("chan-pty-00000000000000bb.sock");
        let win_listener = UnixListener::bind(&ep_win).unwrap();
        let win_srv = tokio::spawn(async move {
            if let Ok((_held, _)) = win_listener.accept().await {
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        });
        let mut win_cand = sample_candidate("s-race", "00000000000000bb", true, true, 20, 0);
        win_cand.record.endpoint = ep_win.to_string_lossy().into_owned();
        win_cand.record.meta.window_id = Some("w-solo".into());
        win_cand.record.shim_pid = 0;
        win_cand.record.shim_creation_time = 0;

        let ep_lose = rt_dir.join("chan-pty-00000000000000cc.sock");
        let lose_listener = UnixListener::bind(&ep_lose).unwrap();
        let mut lose_cand = sample_candidate("s-race", "00000000000000cc", false, true, 10, 0);
        lose_cand.record.endpoint = ep_lose.to_string_lossy().into_owned();
        lose_cand.record.meta.window_id = Some("w-solo".into());
        lose_cand.record.shim_pid = 0;
        lose_cand.record.shim_creation_time = 0;
        lose_cand.hello.prefix.shim_pid = 0;
        lose_cand.hello.prefix.shim_creation_time = 0;
        let lose_hello = lose_cand.hello.clone();
        let lose_srv = tokio::spawn(async move {
            if let Ok((mut s, _)) = lose_listener.accept().await {
                let _ = chan_library::terminal_sessions::sidecar_proto::write_frame_async(
                    &mut s,
                    &chan_library::terminal_sessions::sidecar_proto::SidecarFrame::Hello(Box::new(
                        lose_hello,
                    )),
                )
                .await;
            }
        });

        let mut committed = BTreeMap::new();
        committed.insert(
            committed_session_key(&win_cand.record.meta.tenant_prefix, "s-race"),
            "00000000000000bb".into(),
        );
        let manifest = SidecarRestartManifest {
            version: MANIFEST_VERSION,
            library_id: "lib-test".into(),
            boot_id: current_boot_id(),
            controller_epoch: 1,
            sealed: true,
            committed_incarnations: committed,
            sessions: vec![past_cand.record, win_cand.record, lose_cand.record],
        };
        write_json_atomic(&shared.manifest_path, &manifest).unwrap();

        let restore = StartupRestore::take(
            shared.manifest_path.clone(),
            rt_dir.clone(),
            "lib-test".into(),
            launcher,
            shared,
        )
        .await;

        past_srv.abort();
        win_srv.abort();
        lose_srv.abort();

        // Past-tail cursor candidate must be demoted to unsealed lossy recovery.
        assert_eq!(
            restore.pending.len(),
            1,
            "only s-past should be pending; uncommitted loser s-race must NOT be promoted"
        );
        let past = &restore.pending[0];
        assert_eq!(past.record.meta.session_id, "s-past");
        assert!(!past.sealed_manifest);
        assert!(!past.record.meta.sealed);
        assert_eq!(past.since_pty_seq, 0);
        assert_eq!(past.record.meta.ring_seq, 0);
        assert!(past.record.meta.displayed_replay_b64.is_empty());

        // Transiently unreachable committed winner keeps its record + window
        // unresolved, and the uncommitted loser is NOT promoted into `pending`.
        assert!(restore.retained_unresolved);
        assert!(restore.unresolved_windows.contains("w-solo"));
        assert!(restore
            .unresolved_records
            .iter()
            .any(|r| r.incarnation == "00000000000000bb"));
        assert!(!restore
            .pending
            .iter()
            .any(|p| p.record.incarnation == "00000000000000cc"));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_sweep_fails_and_preserves_manifest_when_live_shim_does_not_retire() {
        use tokio::net::UnixListener;

        let dir = tempfile::Builder::new()
            .prefix("chan-swp-")
            .tempdir_in("/tmp")
            .unwrap();
        let rt_dir = dir.path().join("rt");
        std::fs::create_dir_all(&rt_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&rt_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join("devserver")).unwrap();

        // Create and release sidecar-owner.lock so sweep engages.
        let holder =
            SidecarOwnerLock::acquire(&owner_lock_path(&home), Duration::from_millis(50)).unwrap();
        drop(holder);

        // Bind a mock shim that serves valid Hello with our own live PID
        // (so process_exit_confirmed stays false) and replies Exit without
        // actually exiting.
        let ep = rt_dir.join("chan-pty-00000000000000dd.sock");
        let listener = UnixListener::bind(&ep).unwrap();
        let my_pid = std::process::id();
        let my_ct = chan_workspace::daemon_lock::process_creation_time(my_pid).unwrap_or(0);
        let mut cand = sample_candidate("s-stuck", "00000000000000dd", true, true, 1, my_ct);
        cand.record.endpoint = ep.to_string_lossy().into_owned();
        cand.record.shim_pid = my_pid;
        cand.record.shim_creation_time = my_ct;
        cand.hello.prefix.shim_pid = my_pid;
        cand.hello.prefix.shim_creation_time = my_ct;
        let hello = cand.hello.clone();
        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut s, _)) = listener.accept().await {
                    let _ = chan_library::terminal_sessions::sidecar_proto::write_frame_async(
                        &mut s,
                        &chan_library::terminal_sessions::sidecar_proto::SidecarFrame::Hello(
                            Box::new(hello.clone()),
                        ),
                    )
                    .await;
                    // Read Close request if sent, then reply Exit immediately
                    // while our test PID stays alive so retirement check fails.
                    let mut reader =
                        chan_library::terminal_sessions::sidecar_proto::FrameReader::new();
                    let _ =
                        tokio::time::timeout(Duration::from_millis(200), reader.read_frame(&mut s))
                            .await;
                    let _ = chan_library::terminal_sessions::sidecar_proto::write_frame_async(
                        &mut s,
                        &chan_library::terminal_sessions::sidecar_proto::SidecarFrame::Exit(
                            chan_library::terminal_sessions::sidecar_proto::ShimExit {
                                code: Some(0),
                                signal: None,
                                signal_name: None,
                            },
                        ),
                    )
                    .await;
                }
            }
        });

        let manifest_path = manifest_path_in(&home);
        let manifest = SidecarRestartManifest {
            version: MANIFEST_VERSION,
            library_id: "lib-test".into(),
            boot_id: current_boot_id(),
            controller_epoch: 1,
            sealed: false,
            committed_incarnations: BTreeMap::new(),
            sessions: vec![cand.record],
        };
        write_json_atomic(&manifest_path, &manifest).unwrap();

        let err = sweep_orphaned_sidecars_for_stop(&home, Some(&rt_dir), None)
            .await
            .expect_err("non-retiring live shim must cause stop sweep to fail");
        srv.abort();
        assert!(
            err.to_string().contains("could not be confirmed stopped"),
            "unexpected sweep error: {err}"
        );
        assert!(
            manifest_path.exists(),
            "manifest must be preserved when a live shim failed to retire"
        );
    }

    #[test]
    fn manifest_endpoint_validator_rejects_foreign_paths() {
        let rt = PathBuf::from("/tmp/chan-rt-test");
        #[cfg(unix)]
        {
            assert!(is_valid_sidecar_endpoint_for_runtime_dir(
                "/tmp/chan-rt-test/chan-pty-0123456789abcdef.sock",
                &rt
            ));
            assert!(!is_valid_sidecar_endpoint_for_runtime_dir(
                "/tmp/other/chan-pty-0123456789abcdef.sock",
                &rt
            ));
            assert!(!is_valid_sidecar_endpoint_for_runtime_dir(
                "/tmp/chan-rt-test/chan-control-123.sock",
                &rt
            ));
            assert!(!is_valid_sidecar_endpoint_for_runtime_dir(
                "/tmp/chan-rt-test/../chan-pty-0123456789abcdef.sock",
                &rt
            ));
        }
        #[cfg(windows)]
        {
            assert!(is_valid_sidecar_endpoint_for_runtime_dir(
                r"\\.\pipe\chan-pty-0123456789abcdef",
                &rt
            ));
            assert!(!is_valid_sidecar_endpoint_for_runtime_dir(
                r"\\.\pipe\other-service",
                &rt
            ));
            assert!(!is_valid_sidecar_endpoint_for_runtime_dir(
                r"\\.\pipe\chan-pty-foo\bar",
                &rt
            ));
        }
    }
}

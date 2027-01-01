//! Per-PTY sidecar parking, startup restoration, single-owner election, and
//! wedged-daemon fallback sweeps for non-systemd devserver backends.
//!
//! Activated ONLY when `DevserverConfig::sidecar` is `Some(...)` AND
//! `NOTIFY_SOCKET` is absent/empty (on Linux systemd, `fdstore` wins). Never
//! engages on foreground `chan devserver run`, standalone `chan serve`, or
//! `chan-desktop` local mode.
//!
//! Lock hierarchy (H2):
//! `HomeWriterGuard` (shared) -> `daemon.lock` (`--service=chan` only) ->
//! `sidecar-owner.lock` (exclusive) -> durable monotonic `controller_epoch`
//! persisted in `sidecar-owner.json` BEFORE taking over or spawning any shim.

use std::collections::{HashMap, HashSet};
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
    SidecarSessionImport, SidecarSessionRecord, SidecarSkippedSession, SidecarSpawnRequest,
};
use chan_workspace::daemon_lock::current_boot_id;
use serde::{Deserialize, Serialize};

use super::DevserverState;
use crate::pty_shim::{
    allocate_incarnation_endpoint, connect_and_attach_blocking, default_runtime_dir,
    enumerate_live_endpoints, probe_and_close_endpoint, probe_endpoint_hello, spawn_shim_process,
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
    sessions: Vec<SidecarSessionRecord>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParkerPhase {
    Disabled,
    Active,
    Sealed,
}

/// Exclusive per-`CHAN_HOME` ownership lock (`$CHAN_HOME/devserver/sidecar-owner.lock`)
/// serializing sidecar controller takeover, continuous manifest writes, and
/// wedged-daemon fallback sweeps (H2).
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
    /// a `stop` sweep from creating an owner anchor, H2).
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

fn read_controller_epoch(state_path: &Path) -> u64 {
    std::fs::read(state_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<OwnerState>(&bytes).ok())
        .map(|s| s.controller_epoch)
        .unwrap_or(0)
}

/// Atomically advance and persist the durable monotonic `controller_epoch`
/// while holding `SidecarOwnerLock` (H2).
fn bump_controller_epoch(state_path: &Path, _lock: &SidecarOwnerLock) -> Result<u64> {
    let prev = read_controller_epoch(state_path);
    let next = prev.saturating_add(1).max(1);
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

struct ParkerShared {
    host: Arc<WorkspaceHost>,
    library_id: String,
    controller_epoch: u64,
    manifest_path: PathBuf,
    phase: Mutex<ParkerPhase>,
    sealing: AtomicBool,
    /// Incarnations closed/retired locally, excluded immediately from any
    /// manifest write without needing a registry lock on the closing thread.
    closed_incarnations: Mutex<HashSet<String>>,
    /// Immediate rewrite requested (on session close) vs debounced metadata
    /// rewrite.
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

impl ParkerShared {
    fn snapshot_live_records(&self, seal: bool) -> Vec<SidecarSessionRecord> {
        let closed = self
            .closed_incarnations
            .lock()
            .expect("sidecar closed set poisoned")
            .clone();
        self.host
            .sidecar_manifest_sessions(seal)
            .into_iter()
            .filter(|rec| !closed.contains(&rec.incarnation))
            .collect()
    }

    fn write_entries_locked(
        &self,
        phase: &MutexGuard<'_, ParkerPhase>,
        entries: Vec<SidecarSessionRecord>,
    ) -> Result<()> {
        if entries.is_empty() {
            let _ = std::fs::remove_file(&self.manifest_path);
            return Ok(());
        }
        let manifest = SidecarRestartManifest {
            version: MANIFEST_VERSION,
            library_id: self.library_id.clone(),
            boot_id: current_boot_id(),
            controller_epoch: self.controller_epoch,
            sealed: **phase == ParkerPhase::Sealed,
            sessions: entries,
        };
        write_json_atomic(&self.manifest_path, &manifest)
    }

    fn write_if_active(&self) {
        if self.sealing.load(Ordering::SeqCst) {
            return;
        }
        let phase = self.phase.lock().expect("sidecar parker poisoned");
        if *phase != ParkerPhase::Active || self.sealing.load(Ordering::SeqCst) {
            return;
        }
        let entries = self.snapshot_live_records(false);
        if let Err(err) = self.write_entries_locked(&phase, entries) {
            tracing::warn!(%err, "sidecar manifest rewrite failed");
        }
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
                // Best-effort cleanup of the newly spawned shim if attach failed.
                let rt = self.rt_handle.clone();
                let ep = endpoint.clone();
                let lib = self.library_id.clone();
                let inc = incarnation.clone();
                rt.spawn(async move {
                    let _ = probe_and_close_endpoint(&ep, &lib, Some(&inc), CLOSE_GRACE_MS).await;
                });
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

    fn on_session_committed(&self, _record: SidecarSessionRecord) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        // Synchronous additive manifest write when Active so a newly created
        // terminal is durable before create returns (crash parity). During
        // boot (Disabled), leave the inherited manifest untouched until
        // activate() writes the full reconciled set; crash-lagged boot spawns
        // remain discoverable via live endpoint scan + Hello.meta_json.
        shared.write_if_active();
    }

    fn on_session_metadata_changed(&self, _incarnation: &str) {
        if let Some(shared) = self.shared.upgrade() {
            shared.dirty.notify_one();
        }
    }

    fn on_session_closed(&self, incarnation: &str) {
        if let Some(shared) = self.shared.upgrade() {
            shared
                .closed_incarnations
                .lock()
                .expect("sidecar closed set poisoned")
                .insert(incarnation.to_string());
            shared.urgent.store(true, Ordering::Release);
            shared.dirty.notify_one();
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

        let (owner_lock, controller_epoch) = tokio::task::spawn_blocking(move || -> Result<_> {
            let lock = SidecarOwnerLock::acquire(&lock_path, OWNER_LOCK_WAIT)?;
            let epoch = bump_controller_epoch(&state_path, &lock)?;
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
            closed_incarnations: Mutex::new(HashSet::new()),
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
                    shared.write_if_active();
                })
                .await;
            }
        });

        let restore = StartupRestore::take(
            manifest_path,
            runtime_dir,
            library_id,
            launcher.clone(),
            rt_handle,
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

    /// Disabled -> Active after [`StartupRestore::apply`]: writes the full
    /// live sidecar set (adopted + boot-time spawns) to `sidecar-restart.json`.
    pub(crate) fn activate(&self) {
        {
            let mut phase = self.shared.phase.lock().expect("sidecar parker poisoned");
            if *phase == ParkerPhase::Disabled {
                *phase = ParkerPhase::Active;
            }
        }
        self.shared.write_if_active();
    }

    /// Warm restart handover: detach every live sidecar session (sending
    /// `UpdateMeta` + `Detach` and waiting bounded for `DetachAck`) to capture
    /// exact post-detach `pty_seq`, `ring_seq`, `generation`, and
    /// `displayed_replay_b64`, then write the sealed `sidecar-restart.json` so
    /// tenant teardown leaves all preserved shims alive with zero cursor skew.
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
                let entries: Vec<SidecarSessionRecord> = detached
                    .into_iter()
                    .filter(|rec| !closed.contains(&rec.incarnation))
                    .collect();
                if let Err(err) = self.shared.write_entries_locked(&phase, entries) {
                    tracing::warn!(%err, "final sidecar manifest flush failed; crash-grade restore");
                }
            } else {
                // Early shutdown before activation preserves the inherited manifest.
                *phase = ParkerPhase::Sealed;
            }
        }
        count
    }

    /// Stop background writer and release `SidecarOwnerLock` so a replacement
    /// devserver can take ownership cleanly.
    pub(crate) async fn stop(mut self) {
        self.writer.abort();
        let _ = self.writer.await;
        let _ = self.launcher;
        drop(self.owner_lock.take());
    }

    /// Destructive shutdown (`stop`, `SIGTERM`, Ctrl-C, `--kill-sessions`):
    /// seal against new writes, remove `sidecar-restart.json`, stop writer,
    /// and release `SidecarOwnerLock`.
    pub(crate) async fn clear_manifest_and_stop(mut self) {
        self.shared.sealing.store(true, Ordering::SeqCst);
        {
            let mut phase = self.shared.phase.lock().expect("sidecar parker poisoned");
            *phase = ParkerPhase::Sealed;
            let _ = std::fs::remove_file(&self.shared.manifest_path);
        }
        self.writer.abort();
        let _ = self.writer.await;
        let _ = self.launcher;
        drop(self.owner_lock.take());
    }
}

// ---------------------------------------------------------------------------
// StartupRestore: manifest + live endpoint discovery + H2 same-session winner
// ---------------------------------------------------------------------------

struct PendingCandidate {
    record: SidecarSessionRecord,
    hello: HelloFrame,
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
    rt_handle: tokio::runtime::Handle,
    pending: Vec<PendingCandidate>,
    skipped: Vec<String>,
    skipped_sessions: Vec<SidecarSkippedSession>,
    /// Live shims owned by our `library_id` that must be closed in `apply()`
    /// (endpoint, optional expected incarnation).
    endpoints_to_close: Vec<(String, Option<String>)>,
    remove_stale_manifest: bool,
    restored: usize,
}

impl StartupRestore {
    async fn take(
        manifest_path: PathBuf,
        runtime_dir: PathBuf,
        library_id: String,
        launcher: Arc<dyn SidecarLauncher>,
        rt_handle: tokio::runtime::Handle,
    ) -> Self {
        let local_boot = current_boot_id();
        let mut skipped = Vec::new();
        let mut skipped_sessions = Vec::new();
        let mut endpoints_to_close: Vec<(String, Option<String>)> = Vec::new();
        let mut remove_stale_manifest = false;

        // 1. Read optional sidecar-restart.json (if matching version & library).
        let raw_manifest = std::fs::read(&manifest_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<SidecarRestartManifest>(&bytes).ok());

        let mut manifest_by_endpoint: HashMap<String, (SidecarSessionRecord, bool)> =
            HashMap::new();
        if let Some(manifest) = raw_manifest {
            if manifest.version != MANIFEST_VERSION {
                for rec in &manifest.sessions {
                    skipped.push(format!(
                        "session {}: unsupported sidecar manifest version {}",
                        rec.meta.session_id, manifest.version
                    ));
                    skipped_sessions.push(SidecarSkippedSession::from_record(
                        rec,
                        "unsupported sidecar manifest version",
                    ));
                }
            } else if manifest.library_id != library_id {
                for rec in &manifest.sessions {
                    skipped.push(format!(
                        "session {}: sidecar manifest belongs to another library",
                        rec.meta.session_id
                    ));
                    skipped_sessions.push(SidecarSkippedSession::from_record(
                        rec,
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
                        "sidecar manifest predates host reboot",
                    ));
                }
                remove_stale_manifest = true;
            } else {
                for rec in manifest.sessions {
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

        // 3. Probe each endpoint via Hello and filter strictly by library_id.
        let mut live_candidates: Vec<PendingCandidate> = Vec::new();
        for endpoint in all_endpoints {
            let manifest_entry = manifest_by_endpoint.remove(&endpoint);
            match probe_endpoint_hello(&endpoint).await {
                Ok(hello) => {
                    if hello.prefix.library_id != library_id {
                        // Belongs to another CHAN_HOME / devserver: never touch!
                        if let Some((rec, _)) = manifest_entry {
                            skipped.push(format!(
                                "session {}: endpoint {} now belongs to another library",
                                rec.meta.session_id, endpoint
                            ));
                            skipped_sessions.push(SidecarSkippedSession::from_record(
                                &rec,
                                "endpoint belongs to another library",
                            ));
                        }
                        continue;
                    }
                    if let Some((mut rec, sealed_manifest)) = manifest_entry {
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
                                "sidecar Hello identity mismatch",
                            ));
                            endpoints_to_close
                                .push((endpoint.clone(), Some(hello.prefix.incarnation.clone())));
                            continue;
                        }
                        let since_pty_seq = rec.meta.pty_seq.min(hello.body.pty_seq_tail);
                        rec.shim_pid = hello.prefix.shim_pid;
                        rec.shim_creation_time = hello.prefix.shim_creation_time;
                        rec.child_creation_time = hello.body.child_creation_time;
                        rec.meta.child_pid = hello.body.child_pid;
                        live_candidates.push(PendingCandidate {
                            record: rec,
                            hello,
                            from_manifest: true,
                            sealed_manifest,
                            since_pty_seq,
                        });
                    } else {
                        // Discovered via runtime dir scan (crash-lagged spawn):
                        // reconstruct ParkedSessionMeta from Hello.body.meta_json.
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
                    #[cfg(unix)]
                    if manifest_entry.is_some() {
                        let _ = std::fs::remove_file(&endpoint);
                    }
                    if let Some((rec, _)) = manifest_entry {
                        let reason = format!("sidecar unreachable at {endpoint}: {err}");
                        skipped.push(format!("session {}: {reason}", rec.meta.session_id));
                        skipped_sessions.push(SidecarSkippedSession::from_record(&rec, reason));
                    }
                }
            }
        }

        // 4. H2 Same-session replacement winner rule: if two live incarnations
        //    answer for the same `(tenant_prefix, session_id)`, keep ONE
        //    deterministic winner and close every loser immediately.
        let (winners, losers) = select_same_session_winners(live_candidates);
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
            rt_handle,
            pending: winners,
            skipped,
            skipped_sessions,
            endpoints_to_close,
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
    /// closes skipped/orphan shims, cleans up skipped terminal windows, and
    /// removes the manifest if nothing was restored.
    pub(crate) fn apply(mut self, state: &DevserverState) {
        if self.pending.is_empty()
            && self.skipped.is_empty()
            && self.skipped_sessions.is_empty()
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
                            "sidecar library id mismatch",
                        ));
                }
            }
        }

        // Close every unmatched/orphan or skipped live shim belonging to this
        // library synchronously on a dedicated helper thread driving rt_handle
        // (safe whether called from multi-thread or current-thread runtimes).
        if !self.endpoints_to_close.is_empty() {
            let endpoints = std::mem::take(&mut self.endpoints_to_close);
            let library_id = self.library_id.clone();
            let rt = self.rt_handle.clone();
            let _ = std::thread::Builder::new()
                .name("chan-sidecar-cleanup".into())
                .spawn(move || {
                    rt.block_on(async move {
                        for (endpoint, inc) in endpoints {
                            let _ = probe_and_close_endpoint(
                                &endpoint,
                                &library_id,
                                inc.as_deref(),
                                CLOSE_GRACE_MS,
                            )
                            .await;
                        }
                    });
                })
                .and_then(|h| h.join().map_err(|_| std::io::Error::other("join failed")));
        }

        self.skipped.extend(
            state
                .host
                .cleanup_skipped_sidecar_sessions(&self.skipped_sessions),
        );

        if self.restored == 0 || self.remove_stale_manifest {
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
        let mut endpoint_by_incarnation: HashMap<String, (String, Option<String>)> = HashMap::new();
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
                    endpoint_by_incarnation.insert(
                        item.record.incarnation.clone(),
                        (
                            item.record.endpoint.clone(),
                            Some(item.hello.prefix.incarnation.clone()),
                        ),
                    );
                    imports.push(SidecarSessionImport {
                        record: item.record,
                        connection,
                        hello,
                        sealed_manifest: item.sealed_manifest,
                    });
                }
                Err(err) => {
                    let reason =
                        format!("attaching sidecar {} failed: {err}", item.record.endpoint);
                    self.skipped
                        .push(format!("session {}: {reason}", item.record.meta.session_id));
                    self.skipped_sessions
                        .push(SidecarSkippedSession::from_record(&item.record, reason));
                    self.endpoints_to_close.push((
                        item.record.endpoint.clone(),
                        Some(item.hello.prefix.incarnation.clone()),
                    ));
                }
            }
        }
        if imports.is_empty() {
            return;
        }
        let report = state.host.restore_sidecar_terminal_sessions(imports);
        self.restored += report.restored;
        self.skipped.extend(report.skipped);
        for skipped_sess in report.skipped_sessions {
            if let Some(ep) = endpoint_by_incarnation.remove(&skipped_sess.incarnation) {
                self.endpoints_to_close.push(ep);
            }
            self.skipped_sessions.push(skipped_sess);
        }
    }
}

fn boot_ids_conflict(recorded: Option<&str>, current: Option<&str>) -> bool {
    match (recorded, current) {
        (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => a != b,
        _ => false,
    }
}

/// Deterministic H2 winner key for two live incarnations sharing the same
/// `(tenant_prefix, session_id)` after an abrupt crash mid-replacement:
/// manifest-committed > non-manifest, then highest `committed_at_ms`, then
/// highest `shim_creation_time`, then lexicographically highest `incarnation`.
fn winner_rank(candidate: &PendingCandidate) -> (bool, u64, u64, &str) {
    (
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
// Wedged-daemon / server-absent `stop` fallback sweep (H2)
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

/// Sweep orphaned live sidecars belonging to `chan_home` during `chan devserver
/// stop` (or `--kill-sessions`) when the devserver process is absent or wedged.
///
/// Safety invariants (H2):
/// - Serializes against an EXISTING `sidecar-owner.lock` WITHOUT creating the
///   lock file, preserving read-only `HomeWriterGuard` stop exemption and
///   refusing to sweep if an active devserver holds ownership.
/// - Re-verifies frozen `HelloPrefix.library_id == library_id` (and peer
///   UID/SID) on every endpoint before sending frozen `Close`.
/// - Only removes `sidecar-restart.json` when the home is writable and
///   compatible (`HomeWriterGuard::with_compatible_home_in`).
pub async fn sweep_orphaned_sidecars_for_stop(
    chan_home: &Path,
    runtime_dir_override: Option<&Path>,
) -> Result<usize> {
    let lock_path = owner_lock_path(chan_home);
    let state_path = owner_state_path(chan_home);
    let manifest_path = manifest_path_in(chan_home);

    let _owner_guard = SidecarOwnerLock::try_acquire_existing(&lock_path)?;
    let epoch_before = read_controller_epoch(&state_path);

    let Some(library_id) = read_library_id_for_sweep(chan_home) else {
        return Ok(0);
    };
    let runtime_dir = runtime_dir_override
        .map(Path::to_path_buf)
        .unwrap_or_else(default_runtime_dir);

    let mut endpoints: Vec<String> = std::fs::read(&manifest_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<SidecarRestartManifest>(&bytes).ok())
        .filter(|m| m.library_id == library_id)
        .map(|m| m.sessions.into_iter().map(|s| s.endpoint).collect())
        .unwrap_or_default();
    endpoints.extend(enumerate_live_endpoints(&runtime_dir));
    endpoints.sort();
    endpoints.dedup();

    let mut closed = 0usize;
    for endpoint in endpoints {
        if read_controller_epoch(&state_path) != epoch_before {
            bail!("a new devserver took sidecar ownership during stop sweep");
        }
        if let Ok(Some(_exit)) =
            probe_and_close_endpoint(&endpoint, &library_id, None, CLOSE_GRACE_MS).await
        {
            closed += 1;
        }
    }

    let _ = chan_workspace::home_writer_guard::HomeWriterGuard::with_compatible_home_in(
        chan_home,
        || {
            let _ = std::fs::remove_file(&manifest_path);
        },
    );
    Ok(closed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chan_library::terminal_sessions::sidecar_proto::{HelloBody, HelloPrefix};
    use chan_library::terminal_sessions::StoredPtySize;

    fn sample_candidate(
        session_id: &str,
        incarnation: &str,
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
                meta_json: String::new(),
            },
        };
        PendingCandidate {
            record,
            hello,
            from_manifest,
            sealed_manifest: false,
            since_pty_seq: 0,
        }
    }

    #[test]
    fn same_session_winner_prefers_manifest_then_commit_time_then_incarnation() {
        let a = sample_candidate("s1", "0000000000000001", true, 1000, 500);
        let b = sample_candidate("s1", "0000000000000002", true, 2000, 400);
        let c = sample_candidate("s1", "0000000000000003", false, 9999, 999);
        let (winners, losers) = select_same_session_winners(vec![a, b, c]);
        assert_eq!(winners.len(), 1);
        assert_eq!(winners[0].record.incarnation, "0000000000000002");
        assert_eq!(losers.len(), 2);
    }

    #[test]
    fn owner_lock_refuses_second_holder_and_existing_probe_never_creates_file() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = owner_lock_path(dir.path());
        assert!(!lock_path.exists());

        // Probing a missing lock file must NOT create it (H2).
        let probe = SidecarOwnerLock::try_acquire_existing(&lock_path).unwrap();
        assert!(probe.is_none());
        assert!(!lock_path.exists());

        // Acquiring creates and holds exclusively; existing probe refuses.
        let holder = SidecarOwnerLock::acquire(&lock_path, Duration::from_millis(50)).unwrap();
        let err = SidecarOwnerLock::try_acquire_existing(&lock_path)
            .err()
            .expect("held lock must refuse sweep");
        assert!(err.to_string().contains("held by an active devserver"));

        // Durable monotonic epoch bumps under lock.
        let state_path = owner_state_path(dir.path());
        assert_eq!(bump_controller_epoch(&state_path, &holder).unwrap(), 1);
        assert_eq!(bump_controller_epoch(&state_path, &holder).unwrap(), 2);

        drop(holder);
        // Once released, existing probe acquires cleanly.
        let sweep_guard = SidecarOwnerLock::try_acquire_existing(&lock_path)
            .unwrap()
            .expect("existing released lock");
        drop(sweep_guard);
    }
}

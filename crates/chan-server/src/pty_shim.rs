//! Per-session detached PTY sidecar (`chan __pty-shim`) and client transport.
//!
//! Each windowed devserver terminal on non-systemd platforms runs its OS PTY
//! master and child shell inside a lightweight detached `chan __pty-shim`
//! process. The shim owns the PTY master on std blocking threads and serves
//! authenticated length-prefixed frames over a `tokio::runtime::Builder::new_current_thread`
//! reactor (zero worker threads), keeping `chan-server` `#![forbid(unsafe_code)]`
//! with zero `Cargo.lock` changes.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use chan_library::terminal_sessions::sidecar_proto::{
    decode_frame, decode_hello_prefix, read_bootstrap_json, read_frame_async, read_raw_frame_async,
    write_bootstrap_json, write_frame_async, HelloBody, HelloFrame, HelloPrefix, ShimExit,
    ShimReady, SidecarFrame, SpawnSpec, DEFAULT_EXIT_GRACE_SECS, DEFAULT_ORPHAN_TTL_SECS,
    ERR_BAD_FRAME, ERR_CURSOR_PAST_TAIL, ERR_LAPPED, ERR_RESIZE_FAILED, ERR_STALE_EPOCH,
    ERR_UNSUPPORTED_VERSION, MAX_DATA_CHUNK_BYTES, MAX_META_JSON_BYTES, SIDECAR_PROTOCOL_VERSION,
    TAG_HELLO,
};
use chan_library::terminal_sessions::{
    SidecarCommand, SidecarConnection, SidecarEvent, SidecarExpectedIdentity, VtModeTracker,
};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use rand::RngCore;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{oneshot, Notify};

/// Exact hidden subcommand name dispatched pre-tokio and pre-GUI.
pub const PTY_SHIM_SUBCOMMAND: &str = "__pty-shim";

/// Unix `sun_path` limit on macOS/BSD is 104 bytes including the NUL byte.
#[cfg(unix)]
const MAX_UNIX_SUN_PATH_BYTES: usize = 103;
const PTY_READ_BUF_BYTES: usize = 16 * 1024;
const IPC_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const PTY_META_POLL_INTERVAL: Duration = Duration::from_millis(250);
const CLIENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CLIENT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Synchronous pre-tokio / pre-GUI dispatch entrypoint for `chan __pty-shim`.
///
/// Returns `Some(result)` when `argv[1]` is literally `"__pty-shim"` so callers
/// in `crates/chan/src/main.rs` and `desktop/src-tauri/src/main.rs` exit
/// without initializing a multi-threaded Tokio runtime, Tauri GUI, or Windows
/// parent console attach.
pub fn try_run_from_args() -> Option<Result<()>> {
    let first = std::env::args_os().nth(1)?;
    if first != PTY_SHIM_SUBCOMMAND {
        return None;
    }
    Some(run_shim_process())
}

/// Generate a fresh random 64-bit incarnation nonce (`16` lowercase hex chars).
pub fn random_incarnation_id() -> String {
    let mut bytes = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Allocate a random per-incarnation sidecar endpoint path, returning
/// `(incarnation, endpoint)`.
///
/// On Unix the full encoded `sun_path` is checked against 103 bytes (+ NUL <=
/// 104), falling back to `/tmp/chan-control-<uid>` if `preferred_dir` is too
/// long, and failing closed if neither fits. On Windows the pipe name carries
/// a per-user SID hash alongside the random incarnation nonce.
pub fn allocate_incarnation_endpoint(preferred_dir: &Path) -> Result<(String, String)> {
    let incarnation = random_incarnation_id();
    let endpoint = endpoint_for_incarnation(preferred_dir, &incarnation)?;
    Ok((incarnation, endpoint))
}

/// Resolve the default sidecar runtime directory for this process (matching
/// `chan_server::mcp_bridge::unix_socket_dir()` on Unix, unused on Windows
/// where named pipes live under `\\.\pipe\`).
pub fn default_runtime_dir() -> PathBuf {
    #[cfg(unix)]
    {
        crate::mcp_bridge::unix_socket_dir()
    }
    #[cfg(not(unix))]
    {
        PathBuf::new()
    }
}

#[cfg(unix)]
fn endpoint_for_incarnation(preferred_dir: &Path, incarnation: &str) -> Result<String> {
    use std::os::unix::ffi::OsStrExt;
    let filename = format!("chan-pty-{incarnation}.sock");
    let candidate = preferred_dir.join(&filename);
    if candidate.as_os_str().as_bytes().len() <= MAX_UNIX_SUN_PATH_BYTES {
        return Ok(candidate.to_string_lossy().into_owned());
    }
    let fallback = chan_shell::control_socket_fallback_dir_at(Path::new("/tmp")).join(&filename);
    if fallback.as_os_str().as_bytes().len() <= MAX_UNIX_SUN_PATH_BYTES {
        return Ok(fallback.to_string_lossy().into_owned());
    }
    bail!(
        "sidecar unix socket path exceeds {MAX_UNIX_SUN_PATH_BYTES} bytes: {}",
        candidate.display()
    );
}

#[cfg(windows)]
fn windows_user_sid_hash() -> Result<String> {
    let sid = chan_winpipe::current_account_sid()
        .context("reading current Windows account SID for sidecar pipe")?;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in sid.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Ok(format!("{hash:016x}"))
}

#[cfg(windows)]
fn endpoint_for_incarnation(_preferred_dir: &Path, incarnation: &str) -> Result<String> {
    let sid_hash = windows_user_sid_hash()?;
    Ok(format!(r"\\.\pipe\chan-pty-{sid_hash}-{incarnation}"))
}

#[cfg(not(any(unix, windows)))]
fn endpoint_for_incarnation(_preferred_dir: &Path, _incarnation: &str) -> Result<String> {
    bail!("PTY sidecar transport is unsupported on this platform");
}

/// Enumerate candidate live sidecar endpoints under `runtime_dir` (and Unix
/// fallback dir) for startup orphan discovery and wedged-daemon `stop` sweeps.
pub fn enumerate_live_endpoints(runtime_dir: &Path) -> Vec<String> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut dirs = vec![runtime_dir.to_path_buf()];
        let probe_len = runtime_dir
            .join("chan-pty-0000000000000000.sock")
            .as_os_str()
            .as_bytes()
            .len();
        let fallback = chan_shell::control_socket_fallback_dir_at(Path::new("/tmp"));
        if fallback != runtime_dir
            && (probe_len > MAX_UNIX_SUN_PATH_BYTES || runtime_dir == default_runtime_dir())
        {
            dirs.push(fallback);
        }
        let mut out = Vec::new();
        for dir in dirs {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                if name_str.starts_with("chan-pty-") && name_str.ends_with(".sock") {
                    out.push(entry.path().to_string_lossy().into_owned());
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }
    #[cfg(windows)]
    {
        let _ = runtime_dir;
        let Ok(sid_hash) = windows_user_sid_hash() else {
            return Vec::new();
        };
        let prefix = format!("chan-pty-{sid_hash}-");
        let Ok(entries) = std::fs::read_dir(r"\\.\pipe\") else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            if let Some(name_str) = name.to_str() {
                if name_str.starts_with(&prefix) {
                    out.push(format!(r"\\.\pipe\{name_str}"));
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = runtime_dir;
        Vec::new()
    }
}

/// Neutral working directory for `__pty-shim` so it never holds `CHAN_HOME` or
/// a temporary test directory open (preventing Windows `/PURGE` or tempdir
/// cleanup locks).
fn neutral_shim_cwd() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("SystemRoot")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/")
    }
}

// ---------------------------------------------------------------------------
// Shim process implementation (`chan __pty-shim`)
// ---------------------------------------------------------------------------

struct ShimRingState {
    ring: VecDeque<u8>,
    cap: usize,
    head_seq: u64,
    tail_seq: u64,
    vt: VtModeTracker,
    rows: u16,
    cols: u16,
    px_w: u16,
    px_h: u16,
    fg_pgrp: Option<u32>,
    echo: Option<bool>,
    exited: Option<ShimExit>,
    exited_at: Option<Instant>,
    reader_eof: bool,
    meta_json: String,
    input_fenced: bool,
    closing: bool,
}

impl ShimRingState {
    fn new(spec: &SpawnSpec) -> Self {
        Self {
            ring: VecDeque::new(),
            cap: spec.ring_bytes.max(MAX_DATA_CHUNK_BYTES),
            head_seq: 0,
            tail_seq: 0,
            vt: VtModeTracker::new(),
            rows: spec.rows.max(1),
            cols: spec.cols.max(1),
            px_w: spec.px_w,
            px_h: spec.px_h,
            fg_pgrp: None,
            echo: None,
            exited: None,
            exited_at: None,
            reader_eof: false,
            meta_json: spec.initial_meta_json.clone(),
            input_fenced: false,
            closing: false,
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.vt.feed(bytes);
        if bytes.len() >= self.cap {
            let keep = &bytes[bytes.len() - self.cap..];
            self.ring.clear();
            self.ring.extend(keep.iter().copied());
            self.tail_seq = self.tail_seq.saturating_add(bytes.len() as u64);
            self.head_seq = self.tail_seq.saturating_sub(self.ring.len() as u64);
            return;
        }
        let overflow = self
            .ring
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(self.cap);
        if overflow > 0 {
            self.ring.drain(..overflow);
            self.head_seq = self.head_seq.saturating_add(overflow as u64);
        }
        self.ring.extend(bytes.iter().copied());
        self.tail_seq = self.tail_seq.saturating_add(bytes.len() as u64);
    }

    fn hello_frame(
        &self,
        prefix: &HelloPrefix,
        child_pid: Option<u32>,
        child_creation_time: u64,
    ) -> HelloFrame {
        HelloFrame {
            prefix: prefix.clone(),
            body: HelloBody {
                child_pid,
                child_creation_time,
                rows: self.rows,
                cols: self.cols,
                px_w: self.px_w,
                px_h: self.px_h,
                exited: self.exited.clone(),
                pty_seq_head: self.head_seq,
                pty_seq_tail: self.tail_seq,
                fg_pgrp: self.fg_pgrp,
                echo: self.echo,
                alt_screen: self.vt.alt_screen(),
                private_modes: self.vt.private_modes(),
                meta_json: self.meta_json.clone(),
            },
        }
    }

    /// Capture a fixed exclusive `[start..end]` replay snapshot and matching
    /// VT state atomically at `Attach`. Never holds the lock across I/O.
    fn snapshot_replay(&self, since_pty_seq: u64) -> std::result::Result<ReplaySnapshot, String> {
        if since_pty_seq > self.tail_seq {
            return Err(format!(
                "cursor {since_pty_seq} is past shim tail {}",
                self.tail_seq
            ));
        }
        let lossy = since_pty_seq < self.head_seq;
        let start = since_pty_seq.max(self.head_seq);
        let end = self.tail_seq;
        let offset = (start - self.head_seq) as usize;
        let count = (end - start) as usize;
        let mut bytes = Vec::with_capacity(count);
        for &b in self.ring.iter().skip(offset).take(count) {
            bytes.push(b);
        }
        Ok(ReplaySnapshot {
            start,
            end,
            lossy,
            alt_screen: self.vt.alt_screen(),
            private_modes: self.vt.private_modes(),
            bytes,
        })
    }

    /// Pull the next `<= 64 KiB` live output chunk starting at `cursor`.
    fn read_from(&self, cursor: u64) -> LiveRead {
        if cursor < self.head_seq {
            return LiveRead::Lapped {
                new_cursor: self.tail_seq,
                alt_screen: self.vt.alt_screen(),
                private_modes: self.vt.private_modes(),
            };
        }
        if cursor >= self.tail_seq {
            return LiveRead::CaughtUp;
        }
        let offset = (cursor - self.head_seq) as usize;
        let avail = (self.tail_seq - cursor) as usize;
        let take = avail.min(MAX_DATA_CHUNK_BYTES);
        let mut bytes = Vec::with_capacity(take);
        for &b in self.ring.iter().skip(offset).take(take) {
            bytes.push(b);
        }
        LiveRead::Chunk {
            start: cursor,
            bytes,
        }
    }
}

struct ReplaySnapshot {
    start: u64,
    end: u64,
    lossy: bool,
    alt_screen: bool,
    private_modes: Vec<u16>,
    bytes: Vec<u8>,
}

enum LiveRead {
    CaughtUp,
    Chunk {
        start: u64,
        bytes: Vec<u8>,
    },
    Lapped {
        new_cursor: u64,
        alt_screen: bool,
        private_modes: Vec<u16>,
    },
}

enum PtyWriteJob {
    Input(Vec<u8>),
    InputSequence {
        gap_ms: u32,
        parts: Vec<Vec<u8>>,
    },
    ProgramStatusReply(Vec<u8>),
    Resize {
        size: PtySize,
        ack: oneshot::Sender<std::result::Result<PtySize, String>>,
    },
    Redraw,
}

#[cfg(unix)]
struct UnixEndpointGuard(PathBuf);

#[cfg(unix)]
impl Drop for UnixEndpointGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Run the `__pty-shim` process directly on the current OS thread (reading
/// `SpawnSpec` from stdin, emitting `ShimReady` on stdout, and hosting the
/// single-threaded IPC loop until exit/close).
pub fn run_shim_process() -> Result<()> {
    let spec: SpawnSpec = read_bootstrap_json(&mut io::stdin().lock())
        .context("reading SpawnSpec from __pty-shim stdin")?;

    // Start a new session on Unix so `launchctl bootout` (without
    // AbandonProcessGroup) and parent terminal teardown do not kill this shim.
    #[cfg(unix)]
    let _ = rustix::process::setsid();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building current_thread runtime for __pty-shim")?;

    rt.block_on(async move {
        let setup = setup_shim_runtime(spec).await;
        match setup {
            Ok((ready, runtime)) => {
                let mut stdout = io::stdout().lock();
                if let Err(err) = write_bootstrap_json(&mut stdout, &ready) {
                    tracing::debug!(%err, "failed to write ShimReady to parent stdout");
                }
                drop(stdout);
                runtime.run().await;
                Ok(())
            }
            Err(err) => {
                let mut stdout = io::stdout().lock();
                let _ = write_bootstrap_json(
                    &mut stdout,
                    &ShimReady::Err {
                        message: err.to_string(),
                    },
                );
                Err(err)
            }
        }
    })
}

enum ShimListener {
    #[cfg(unix)]
    Unix {
        listener: tokio::net::UnixListener,
        _guard: UnixEndpointGuard,
    },
    #[cfg(windows)]
    Windows {
        pipe_name: String,
        next: tokio::net::windows::named_pipe::NamedPipeServer,
    },
}

struct ShimRuntime {
    spec: SpawnSpec,
    prefix: HelloPrefix,
    child_pid: Option<u32>,
    child_creation_time: u64,
    listener: ShimListener,
    state: Arc<Mutex<ShimRingState>>,
    ring_notify: Arc<Notify>,
    meta_notify: Arc<Notify>,
    exit_notify: Arc<Notify>,
    eof_notify: Arc<Notify>,
    write_tx: std::sync::mpsc::SyncSender<PtyWriteJob>,
    master_holder: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    #[cfg(unix)]
    master_fd: Option<Arc<std::os::fd::OwnedFd>>,
    child_killer: Arc<Mutex<Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>>>,
}

async fn setup_shim_runtime(spec: SpawnSpec) -> Result<(ShimReady, ShimRuntime)> {
    #[cfg(unix)]
    let listener = {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        let path = PathBuf::from(&spec.endpoint);
        if path.as_os_str().as_bytes().len() > MAX_UNIX_SUN_PATH_BYTES {
            bail!(
                "sidecar endpoint exceeds {MAX_UNIX_SUN_PATH_BYTES} bytes: {}",
                path.display()
            );
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        // Restrict socket creation mode to 0600, then restore the caller's
        // saved umask immediately before spawning the user shell so 0077 never
        // leaks into files created inside chan terminals.
        let prev_umask = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
        let bound = tokio::net::UnixListener::bind(&path);
        rustix::process::umask(prev_umask);
        let listener = bound.with_context(|| format!("binding {}", path.display()))?;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        ShimListener::Unix {
            listener,
            _guard: UnixEndpointGuard(path),
        }
    };

    #[cfg(windows)]
    let listener = {
        use tokio::net::windows::named_pipe::ServerOptions;
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(true).reject_remote_clients(true);
        let next = chan_winpipe::create_owner_only(&opts, &spec.endpoint)
            .with_context(|| format!("creating owner-only sidecar pipe {}", spec.endpoint))?;
        ShimListener::Windows {
            pipe_name: spec.endpoint.clone(),
            next,
        }
    };

    if spec.argv.is_empty() {
        bail!("SpawnSpec argv must not be empty");
    }
    let size = PtySize {
        rows: spec.rows.max(1),
        cols: spec.cols.max(1),
        pixel_width: spec.px_w,
        pixel_height: spec.px_h,
    };
    let pty_system = native_pty_system();
    let pair = pty_system.openpty(size).context("opening sidecar PTY")?;

    let mut cmd = CommandBuilder::from_argv(spec.argv.iter().map(Into::into).collect());
    cmd.cwd(&spec.cwd);
    cmd.env_clear();
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }

    let mut child = pair
        .slave
        .spawn_command(cmd)
        .context("spawning child command inside __pty-shim")?;
    let child_pid = child.process_id();
    let child_creation_time = child_pid
        .and_then(chan_workspace::daemon_lock::process_creation_time)
        .unwrap_or(0);
    let killer = child.clone_killer();
    #[cfg(unix)]
    let master_fd = chan_library::terminal_sessions::dup_pty_master(pair.master.as_ref())
        .ok()
        .map(Arc::new);
    drop(pair.slave);

    let mut reader = pair
        .master
        .try_clone_reader()
        .context("cloning sidecar PTY reader")?;
    let mut writer = pair
        .master
        .take_writer()
        .context("taking sidecar PTY writer")?;
    let master_holder: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>> =
        Arc::new(Mutex::new(Some(pair.master)));

    let shim_pid = std::process::id();
    let shim_creation_time =
        chan_workspace::daemon_lock::process_creation_time(shim_pid).unwrap_or(0);
    let prefix = HelloPrefix {
        version: SIDECAR_PROTOCOL_VERSION,
        library_id: spec.library_id.clone(),
        tenant_id: spec.tenant_id.clone(),
        session_id: spec.session_id.clone(),
        incarnation: spec.incarnation.clone(),
        shim_pid,
        shim_creation_time,
    };

    let state = Arc::new(Mutex::new(ShimRingState::new(&spec)));
    let ring_notify = Arc::new(Notify::new());
    let meta_notify = Arc::new(Notify::new());
    let exit_notify = Arc::new(Notify::new());
    let eof_notify = Arc::new(Notify::new());
    let (write_tx, write_rx) = std::sync::mpsc::sync_channel::<PtyWriteJob>(64);

    // 1. Dedicated std blocking PTY reader: never writes to IPC sockets/pipes.
    {
        let state = state.clone();
        let ring_notify = ring_notify.clone();
        let meta_notify = meta_notify.clone();
        let eof_notify = eof_notify.clone();
        #[cfg(unix)]
        let master_fd_reader = master_fd.clone();
        std::thread::Builder::new()
            .name("pty-shim-reader".into())
            .spawn(move || {
                let mut buf = [0u8; PTY_READ_BUF_BYTES];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let mut meta_changed = false;
                            #[cfg(unix)]
                            let sampled = master_fd_reader.as_deref().map(|fd| {
                                use std::os::fd::AsFd;
                                (
                                    chan_library::terminal_sessions::pty_foreground_pgrp(
                                        fd.as_fd(),
                                    ),
                                    Some(chan_library::terminal_sessions::pty_echoes_query(
                                        fd.as_fd(),
                                    )),
                                )
                            });
                            #[cfg(not(unix))]
                            let sampled: Option<(
                                Option<u32>,
                                Option<bool>,
                            )> = None;

                            {
                                let mut guard = state.lock().expect("shim state poisoned");
                                guard.append(&buf[..n]);
                                if let Some((fg, echo)) = sampled {
                                    if guard.fg_pgrp != fg || guard.echo != echo {
                                        guard.fg_pgrp = fg;
                                        guard.echo = echo;
                                        meta_changed = true;
                                    }
                                }
                            }
                            ring_notify.notify_waiters();
                            if meta_changed {
                                meta_notify.notify_waiters();
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                {
                    let mut guard = state.lock().expect("shim state poisoned");
                    guard.reader_eof = true;
                }
                eof_notify.notify_waiters();
            })
            .context("spawning pty-shim-reader thread")?;
    }

    // 2. Dedicated std blocking PTY writer: handles Input / Resize / Redraw
    //    without blocking the IPC reactor or Close escalation.
    {
        let state = state.clone();
        let master_holder = master_holder.clone();
        #[cfg(unix)]
        let master_fd_writer = master_fd.clone();
        std::thread::Builder::new()
            .name("pty-shim-writer".into())
            .spawn(move || {
                for job in write_rx {
                    match job {
                        PtyWriteJob::Input(data) => {
                            if state.lock().expect("shim state poisoned").input_fenced {
                                continue;
                            }
                            let _ = writer.write_all(&data);
                            let _ = writer.flush();
                        }
                        PtyWriteJob::InputSequence { gap_ms, parts } => {
                            for (idx, part) in parts.into_iter().enumerate() {
                                if state.lock().expect("shim state poisoned").input_fenced {
                                    break;
                                }
                                if idx > 0 && gap_ms > 0 {
                                    std::thread::sleep(Duration::from_millis(u64::from(gap_ms)));
                                }
                                if writer.write_all(&part).is_err() {
                                    break;
                                }
                                let _ = writer.flush();
                            }
                        }
                        PtyWriteJob::ProgramStatusReply(bytes) => {
                            if state.lock().expect("shim state poisoned").input_fenced {
                                continue;
                            }
                            #[cfg(unix)]
                            let echoes = master_fd_writer.as_deref().is_some_and(|fd| {
                                use std::os::fd::AsFd;
                                chan_library::terminal_sessions::pty_echoes_query(fd.as_fd())
                            });
                            #[cfg(not(unix))]
                            let echoes = false;
                            if !echoes {
                                let _ = writer.write_all(&bytes);
                                let _ = writer.flush();
                            }
                        }
                        PtyWriteJob::Resize { size, ack } => {
                            let res = {
                                let guard = master_holder.lock().expect("master holder poisoned");
                                match guard.as_ref() {
                                    Some(master) => master
                                        .resize(size)
                                        .map(|()| size)
                                        .map_err(|e| e.to_string()),
                                    None => Err("PTY master already closed".into()),
                                }
                            };
                            if let Ok(applied) = res {
                                let mut s = state.lock().expect("shim state poisoned");
                                s.rows = applied.rows;
                                s.cols = applied.cols;
                                s.px_w = applied.pixel_width;
                                s.px_h = applied.pixel_height;
                            }
                            let _ = ack.send(res);
                        }
                        PtyWriteJob::Redraw => {
                            let size = {
                                let s = state.lock().expect("shim state poisoned");
                                PtySize {
                                    rows: s.rows,
                                    cols: s.cols,
                                    pixel_width: s.px_w,
                                    pixel_height: s.px_h,
                                }
                            };
                            let wobbled = PtySize {
                                cols: if size.cols > 1 {
                                    size.cols - 1
                                } else {
                                    size.cols + 1
                                },
                                ..size
                            };
                            let guard = master_holder.lock().expect("master holder poisoned");
                            if let Some(master) = guard.as_ref() {
                                let _ = master.resize(wobbled);
                                drop(guard);
                                std::thread::sleep(Duration::from_millis(10));
                                let guard = master_holder.lock().expect("master holder poisoned");
                                if let Some(master) = guard.as_ref() {
                                    let _ = master.resize(size);
                                }
                            }
                        }
                    }
                }
            })
            .context("spawning pty-shim-writer thread")?;
    }

    // 3. Dedicated child waiter: observes child exit independently of PTY EOF.
    {
        let state = state.clone();
        let exit_notify = exit_notify.clone();
        std::thread::Builder::new()
            .name("pty-shim-waiter".into())
            .spawn(move || {
                let exit = match child.wait() {
                    Ok(status) => {
                        let code = i32::try_from(status.exit_code()).ok();
                        ShimExit { code, signal: None }
                    }
                    Err(_) => ShimExit {
                        code: Some(1),
                        signal: None,
                    },
                };
                {
                    let mut guard = state.lock().expect("shim state poisoned");
                    if guard.exited.is_none() {
                        guard.exited = Some(exit);
                        guard.exited_at = Some(Instant::now());
                    }
                }
                exit_notify.notify_waiters();
            })
            .context("spawning pty-shim-waiter thread")?;
    }

    let ready = ShimReady::Ok {
        shim_pid,
        shim_creation_time,
        child_pid,
        child_creation_time,
    };
    let runtime = ShimRuntime {
        spec,
        prefix,
        child_pid,
        child_creation_time,
        listener,
        state,
        ring_notify,
        meta_notify,
        exit_notify,
        eof_notify,
        write_tx,
        master_holder,
        #[cfg(unix)]
        master_fd,
        child_killer: Arc::new(Mutex::new(Some(killer))),
    };
    Ok((ready, runtime))
}

/// Trigger independent H4 termination without ever queuing behind blocked PTY
/// writes: fence input, escalate HUP/TERM -> KILL on Unix (or drop MasterPty on
/// a dedicated thread while reader drains + kill child on Windows), wait bounded
/// for child exit + reader EOF, and return the terminal `ShimExit`.
fn trigger_independent_close(
    state: Arc<Mutex<ShimRingState>>,
    child_pid: Option<u32>,
    child_killer: Arc<Mutex<Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>>>,
    master_holder: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    exit_notify: Arc<Notify>,
    eof_notify: Arc<Notify>,
    grace_ms: u32,
) -> oneshot::Receiver<ShimExit> {
    let (tx, rx) = oneshot::channel();
    {
        let mut guard = state.lock().expect("shim state poisoned");
        guard.input_fenced = true;
        if let Some(exit) = guard.exited.clone() {
            let _ = tx.send(exit);
            return rx;
        }
        if guard.closing {
            // Another close is already escalating; just wait for exit_notify.
            let state_wait = state.clone();
            tokio::spawn(async move {
                loop {
                    let notified = exit_notify.notified();
                    if let Some(exit) = state_wait
                        .lock()
                        .expect("shim state poisoned")
                        .exited
                        .clone()
                    {
                        let _ = tx.send(exit);
                        return;
                    }
                    if tokio::time::timeout(Duration::from_secs(5), notified)
                        .await
                        .is_err()
                    {
                        let _ = tx.send(ShimExit {
                            code: Some(1),
                            signal: None,
                        });
                        return;
                    }
                }
            });
            return rx;
        }
        guard.closing = true;
    }

    let grace = Duration::from_millis(u64::from(grace_ms.clamp(100, 10_000)));
    // Spawn termination escalation on a detached OS thread so it never stalls
    // the tokio reactor or blocked PTY writes.
    let state_bg = state.clone();
    std::thread::Builder::new()
        .name("pty-shim-close".into())
        .spawn(move || {
            // Drop MasterPty on its own teardown thread so on Windows
            // ClosePseudoConsole never deadlocks while the reader drains to EOF.
            if let Some(master) = master_holder.lock().expect("master holder poisoned").take() {
                let _ = std::thread::Builder::new()
                    .name("pty-shim-master-drop".into())
                    .spawn(move || drop(master));
            }

            #[cfg(unix)]
            if let Some(pid) = child_pid.and_then(|p| i32::try_from(p).ok()) {
                if let Some(p) = rustix::process::Pid::from_raw(pid) {
                    let _ = rustix::process::kill_process_group(p, rustix::process::Signal::HUP);
                    let _ = rustix::process::kill_process_group(p, rustix::process::Signal::TERM);
                    let _ = rustix::process::kill_process(p, rustix::process::Signal::TERM);
                }
            }

            let deadline = Instant::now() + grace;
            while Instant::now() < deadline {
                if state_bg
                    .lock()
                    .expect("shim state poisoned")
                    .exited
                    .is_some()
                {
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }

            #[cfg(unix)]
            if let Some(pid) = child_pid.and_then(|p| i32::try_from(p).ok()) {
                if let Some(p) = rustix::process::Pid::from_raw(pid) {
                    let _ = rustix::process::kill_process_group(p, rustix::process::Signal::KILL);
                    let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
                }
            }
            if let Some(mut killer) = child_killer.lock().expect("child killer poisoned").take() {
                let _ = killer.kill();
            }
        })
        .ok();

    tokio::spawn(async move {
        let exit_deadline = Instant::now() + grace + Duration::from_secs(2);
        let exit = loop {
            let notified = exit_notify.notified();
            if let Some(exit) = state.lock().expect("shim state poisoned").exited.clone() {
                break exit;
            }
            let remaining = exit_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || tokio::time::timeout(remaining, notified).await.is_err() {
                break ShimExit {
                    code: Some(1),
                    signal: None,
                };
            }
        };
        // Bounded final reader drain after child exit.
        let eof_deadline = Instant::now() + Duration::from_millis(500);
        while !state.lock().expect("shim state poisoned").reader_eof {
            let notified = eof_notify.notified();
            let remaining = eof_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || tokio::time::timeout(remaining, notified).await.is_err() {
                break;
            }
        }
        let _ = tx.send(exit);
    });
    rx
}

struct ActiveController {
    epoch: u64,
    cancel: oneshot::Sender<()>,
}

enum AcceptedStream {
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
    #[cfg(windows)]
    Windows(tokio::net::windows::named_pipe::NamedPipeServer),
}

async fn accept_next_listener(listener: &mut ShimListener) -> io::Result<AcceptedStream> {
    match listener {
        #[cfg(unix)]
        ShimListener::Unix { listener, .. } => {
            let (stream, _) = listener.accept().await?;
            Ok(AcceptedStream::Unix(stream))
        }
        #[cfg(windows)]
        ShimListener::Windows { pipe_name, next } => {
            use tokio::net::windows::named_pipe::ServerOptions;
            next.connect().await?;
            // Re-arm standby instance immediately so a superseding Attach
            // never hits ERROR_PIPE_BUSY.
            let mut opts = ServerOptions::new();
            opts.first_pipe_instance(false).reject_remote_clients(true);
            let standby = chan_winpipe::create_owner_only(&opts, pipe_name.as_str())?;
            let connected = std::mem::replace(next, standby);
            Ok(AcceptedStream::Windows(connected))
        }
    }
}

impl ShimRuntime {
    async fn run(mut self) {
        let orphan_ttl = Duration::from_secs(if self.spec.orphan_ttl_secs == 0 {
            DEFAULT_ORPHAN_TTL_SECS
        } else {
            self.spec.orphan_ttl_secs
        });
        let exit_grace = Duration::from_secs(if self.spec.exit_grace_secs == 0 {
            DEFAULT_EXIT_GRACE_SECS
        } else {
            self.spec.exit_grace_secs
        });

        let mut current_epoch: u64 = 0;
        let mut active: Option<ActiveController> = None;
        let mut detached_since: Option<Instant> = Some(Instant::now());
        let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let shutdown_tx = Arc::new(Mutex::new(Some(shutdown_tx)));

        loop {
            let sleep_until = {
                let guard = self.state.lock().expect("shim state poisoned");
                let mut soonest: Option<Instant> = None;
                if active.is_none() {
                    if let Some(since) = detached_since {
                        soonest = Some(since + orphan_ttl);
                    }
                    if let Some(exited_at) = guard.exited_at {
                        let deadline = exited_at + exit_grace;
                        soonest = Some(match soonest {
                            Some(cur) => cur.min(deadline),
                            None => deadline,
                        });
                    }
                }
                soonest
            };

            let timer = async {
                match sleep_until {
                    Some(deadline) => {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                _ = &mut shutdown_rx => {
                    break;
                }
                Some(finished_epoch) = done_rx.recv() => {
                    if active.as_ref().is_some_and(|c| c.epoch == finished_epoch) {
                        active = None;
                        detached_since = Some(Instant::now());
                    }
                }
                _ = self.exit_notify.notified() => {
                    // Re-evaluate detached exit grace timer on next loop tick.
                }
                _ = timer => {
                    // Orphan TTL or detached-exit grace expired while detached.
                    let rx = trigger_independent_close(
                        self.state.clone(),
                        self.child_pid,
                        self.child_killer.clone(),
                        self.master_holder.clone(),
                        self.exit_notify.clone(),
                        self.eof_notify.clone(),
                        1_500,
                    );
                    let _ = tokio::time::timeout(Duration::from_secs(4), rx).await;
                    break;
                }
                accepted = accept_next_listener(&mut self.listener) => {
                    let stream = match accepted {
                        Ok(stream) => stream,
                        Err(err) => {
                            tracing::debug!(%err, "pty-shim accept failed");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            continue;
                        }
                    };
                    if !peer_is_owner(&stream) {
                        continue;
                    }
                    // Handshake (Hello + first frame: Attach or Close) inline
                    // with a short bound so epoch checks & supersede serialize
                    // deterministically in the accept loop.
                    let hello = self
                        .state
                        .lock()
                        .expect("shim state poisoned")
                        .hello_frame(&self.prefix, self.child_pid, self.child_creation_time);
                    match handshake_connection(
                        stream,
                        hello,
                        current_epoch,
                        &self.state,
                    )
                    .await
                    {
                        HandshakeOutcome::Rejected => {}
                        HandshakeOutcome::CloseRequested { mut stream, grace_ms } => {
                            if let Some(prev) = active.take() {
                                let _ = prev.cancel.send(());
                            }
                            let rx = trigger_independent_close(
                                self.state.clone(),
                                self.child_pid,
                                self.child_killer.clone(),
                                self.master_holder.clone(),
                                self.exit_notify.clone(),
                                self.eof_notify.clone(),
                                grace_ms,
                            );
                            let exit = rx.await.unwrap_or(ShimExit {
                                code: Some(1),
                                signal: None,
                            });
                            let _ = write_accepted_frame(&mut stream, &SidecarFrame::Exit(exit)).await;
                            break;
                        }
                        HandshakeOutcome::Attached {
                            stream,
                            epoch,
                            replay,
                        } => {
                            if let Some(prev) = active.take() {
                                let _ = prev.cancel.send(());
                            }
                            current_epoch = epoch;
                            detached_since = None;
                            let (cancel_tx, cancel_rx) = oneshot::channel();
                            active = Some(ActiveController {
                                epoch,
                                cancel: cancel_tx,
                            });
                            let task_ctx = ControllerTaskCtx {
                                epoch,
                                replay,
                                state: self.state.clone(),
                                ring_notify: self.ring_notify.clone(),
                                meta_notify: self.meta_notify.clone(),
                                exit_notify: self.exit_notify.clone(),
                                eof_notify: self.eof_notify.clone(),
                                write_tx: self.write_tx.clone(),
                                child_pid: self.child_pid,
                                child_killer: self.child_killer.clone(),
                                master_holder: self.master_holder.clone(),
                                #[cfg(unix)]
                                master_fd: self.master_fd.clone(),
                                done_tx: done_tx.clone(),
                                shutdown_tx: shutdown_tx.clone(),
                                cancel_rx,
                            };
                            tokio::spawn(run_attached_controller(stream, task_ctx));
                        }
                    }
                }
            }
        }
    }
}

fn peer_is_owner(stream: &AcceptedStream) -> bool {
    match stream {
        #[cfg(unix)]
        AcceptedStream::Unix(s) => {
            let my_uid = rustix::process::geteuid().as_raw();
            s.peer_cred().is_ok_and(|cred| cred.uid() == my_uid)
        }
        #[cfg(windows)]
        AcceptedStream::Windows(_) => {
            // Owner-only DACL + reject_remote_clients(true) already governs
            // admission on the named pipe instance.
            true
        }
    }
}

enum HandshakeOutcome {
    Rejected,
    CloseRequested {
        stream: AcceptedStream,
        grace_ms: u32,
    },
    Attached {
        stream: AcceptedStream,
        epoch: u64,
        replay: ReplaySnapshot,
    },
}

async fn write_accepted_frame(stream: &mut AcceptedStream, frame: &SidecarFrame) -> io::Result<()> {
    match stream {
        #[cfg(unix)]
        AcceptedStream::Unix(s) => {
            tokio::time::timeout(IPC_WRITE_TIMEOUT, write_frame_async(s, frame))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IPC write timed out"))?
        }
        #[cfg(windows)]
        AcceptedStream::Windows(s) => {
            tokio::time::timeout(IPC_WRITE_TIMEOUT, write_frame_async(s, frame))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IPC write timed out"))?
        }
    }
}

async fn read_accepted_frame(stream: &mut AcceptedStream) -> io::Result<SidecarFrame> {
    match stream {
        #[cfg(unix)]
        AcceptedStream::Unix(s) => read_frame_async(s).await,
        #[cfg(windows)]
        AcceptedStream::Windows(s) => read_frame_async(s).await,
    }
}

async fn handshake_connection(
    mut stream: AcceptedStream,
    hello: HelloFrame,
    current_epoch: u64,
    state: &Arc<Mutex<ShimRingState>>,
) -> HandshakeOutcome {
    if write_accepted_frame(&mut stream, &SidecarFrame::Hello(hello))
        .await
        .is_err()
    {
        return HandshakeOutcome::Rejected;
    }
    let first = match tokio::time::timeout(
        CLIENT_HANDSHAKE_TIMEOUT,
        read_accepted_frame(&mut stream),
    )
    .await
    {
        Ok(Ok(frame)) => frame,
        _ => return HandshakeOutcome::Rejected,
    };
    match first {
        SidecarFrame::Close { grace_ms } => HandshakeOutcome::CloseRequested { stream, grace_ms },
        SidecarFrame::Attach {
            version,
            epoch,
            since_pty_seq,
        } => {
            if version != SIDECAR_PROTOCOL_VERSION {
                let _ = write_accepted_frame(
                    &mut stream,
                    &SidecarFrame::Error {
                        code: ERR_UNSUPPORTED_VERSION,
                        message: format!("unsupported sidecar protocol version {version}"),
                    },
                )
                .await;
                return HandshakeOutcome::Rejected;
            }
            if epoch <= current_epoch {
                let _ = write_accepted_frame(
                    &mut stream,
                    &SidecarFrame::Error {
                        code: ERR_STALE_EPOCH,
                        message: format!("stale epoch {epoch} <= {current_epoch}"),
                    },
                )
                .await;
                return HandshakeOutcome::Rejected;
            }
            let replay_result = {
                state
                    .lock()
                    .expect("shim state poisoned")
                    .snapshot_replay(since_pty_seq)
            };
            let replay = match replay_result {
                Ok(snapshot) => snapshot,
                Err(message) => {
                    let _ = write_accepted_frame(
                        &mut stream,
                        &SidecarFrame::Error {
                            code: ERR_CURSOR_PAST_TAIL,
                            message,
                        },
                    )
                    .await;
                    return HandshakeOutcome::Rejected;
                }
            };
            HandshakeOutcome::Attached {
                stream,
                epoch,
                replay,
            }
        }
        _ => {
            let _ = write_accepted_frame(
                &mut stream,
                &SidecarFrame::Error {
                    code: ERR_BAD_FRAME,
                    message: "expected Attach or Close after Hello".into(),
                },
            )
            .await;
            HandshakeOutcome::Rejected
        }
    }
}

struct ControllerTaskCtx {
    epoch: u64,
    replay: ReplaySnapshot,
    state: Arc<Mutex<ShimRingState>>,
    ring_notify: Arc<Notify>,
    meta_notify: Arc<Notify>,
    exit_notify: Arc<Notify>,
    eof_notify: Arc<Notify>,
    write_tx: std::sync::mpsc::SyncSender<PtyWriteJob>,
    child_pid: Option<u32>,
    child_killer: Arc<Mutex<Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>>>,
    master_holder: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    #[cfg(unix)]
    master_fd: Option<Arc<std::os::fd::OwnedFd>>,
    done_tx: tokio::sync::mpsc::UnboundedSender<u64>,
    shutdown_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    cancel_rx: oneshot::Receiver<()>,
}

async fn run_attached_controller(stream: AcceptedStream, ctx: ControllerTaskCtx) {
    match stream {
        #[cfg(unix)]
        AcceptedStream::Unix(stream) => {
            let (mut read_half, mut write_half) = tokio::io::split(stream);
            run_attached_io(&mut read_half, &mut write_half, ctx).await;
        }
        #[cfg(windows)]
        AcceptedStream::Windows(stream) => {
            // Reunite and explicitly disconnect() the named-pipe server
            // instance on exit/supersede so any wedged client pipe I/O fails
            // promptly instead of lingering until drop/GC.
            let (mut read_half, mut write_half) = tokio::io::split(stream);
            run_attached_io(&mut read_half, &mut write_half, ctx).await;
            let pipe = read_half.unsplit(write_half);
            let _ = pipe.disconnect();
        }
    }
}

async fn run_attached_io<R, W>(reader: &mut R, writer: &mut W, mut ctx: ControllerTaskCtx)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let done_tx = ctx.done_tx.clone();
    let epoch = ctx.epoch;

    // 1. Emit bounded <=64 KiB Replay chunks followed by explicit ReplayEnd
    //    (even when replay bytes are empty).
    let mut seq = ctx.replay.start;
    for chunk in ctx.replay.bytes.chunks(MAX_DATA_CHUNK_BYTES) {
        let frame = SidecarFrame::Replay {
            pty_seq_start: seq,
            bytes: chunk.to_vec(),
        };
        if tokio::time::timeout(IPC_WRITE_TIMEOUT, write_frame_async(writer, &frame))
            .await
            .is_err()
        {
            let _ = done_tx.send(epoch);
            return;
        }
        seq = seq.saturating_add(chunk.len() as u64);
    }
    let replay_end = SidecarFrame::ReplayEnd {
        pty_seq_end: ctx.replay.end,
        lossy: ctx.replay.lossy,
        alt_screen: ctx.replay.alt_screen,
        private_modes: ctx.replay.private_modes,
    };
    if tokio::time::timeout(IPC_WRITE_TIMEOUT, write_frame_async(writer, &replay_end))
        .await
        .is_err()
    {
        let _ = done_tx.send(epoch);
        return;
    }

    let mut cursor = ctx.replay.end;
    let mut meta_tick = tokio::time::interval(PTY_META_POLL_INTERVAL);
    meta_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let (resize_res_tx, mut resize_res_rx) =
        tokio::sync::mpsc::unbounded_channel::<std::result::Result<PtySize, String>>();

    loop {
        // Drain any pending live output chunks from the ring before waiting.
        loop {
            let next_read = ctx
                .state
                .lock()
                .expect("shim state poisoned")
                .read_from(cursor);
            match next_read {
                LiveRead::CaughtUp => break,
                LiveRead::Chunk { start, bytes } => {
                    let len = bytes.len() as u64;
                    let frame = SidecarFrame::Output {
                        pty_seq_start: start,
                        bytes,
                    };
                    if tokio::time::timeout(IPC_WRITE_TIMEOUT, write_frame_async(writer, &frame))
                        .await
                        .is_err()
                    {
                        let _ = done_tx.send(epoch);
                        return;
                    }
                    cursor = start.saturating_add(len);
                }
                LiveRead::Lapped {
                    new_cursor,
                    alt_screen,
                    private_modes,
                } => {
                    cursor = new_cursor;
                    let err_frame = SidecarFrame::Error {
                        code: ERR_LAPPED,
                        message: serde_json::json!({
                            "pty_seq_end": new_cursor,
                            "alt_screen": alt_screen,
                            "private_modes": private_modes,
                        })
                        .to_string(),
                    };
                    if tokio::time::timeout(
                        IPC_WRITE_TIMEOUT,
                        write_frame_async(writer, &err_frame),
                    )
                    .await
                    .is_err()
                    {
                        let _ = done_tx.send(epoch);
                        return;
                    }
                    break;
                }
            }
        }

        // If child exited and ring is caught up, emit Exit once and trigger
        // process shutdown once delivered.
        let maybe_exit = {
            let guard = ctx.state.lock().expect("shim state poisoned");
            if guard.exited.is_some() && guard.reader_eof && cursor >= guard.tail_seq {
                guard.exited.clone()
            } else {
                None
            }
        };
        if let Some(exit) = maybe_exit {
            let _ = tokio::time::timeout(
                IPC_WRITE_TIMEOUT,
                write_frame_async(writer, &SidecarFrame::Exit(exit)),
            )
            .await;
            if let Some(tx) = ctx.shutdown_tx.lock().expect("shutdown tx poisoned").take() {
                let _ = tx.send(());
            }
            let _ = done_tx.send(epoch);
            return;
        }

        let ring_wait = ctx.ring_notify.notified();
        let meta_wait = ctx.meta_notify.notified();
        let exit_wait = ctx.exit_notify.notified();
        let eof_wait = ctx.eof_notify.notified();

        tokio::select! {
            biased;
            _ = &mut ctx.cancel_rx => {
                let _ = done_tx.send(epoch);
                return;
            }
            Some(resize_res) = resize_res_rx.recv() => {
                let frame = match resize_res {
                    Ok(size) => SidecarFrame::ResizeAck {
                        rows: size.rows,
                        cols: size.cols,
                        px_w: size.pixel_width,
                        px_h: size.pixel_height,
                    },
                    Err(message) => SidecarFrame::Error {
                        code: ERR_RESIZE_FAILED,
                        message,
                    },
                };
                if tokio::time::timeout(IPC_WRITE_TIMEOUT, write_frame_async(writer, &frame))
                    .await
                    .is_err()
                {
                    let _ = done_tx.send(epoch);
                    return;
                }
            }
            incoming = read_frame_async(reader) => {
                match incoming {
                    Ok(SidecarFrame::Input(data)) => {
                        let _ = ctx.write_tx.try_send(PtyWriteJob::Input(data));
                    }
                    Ok(SidecarFrame::InputSequence { gap_ms, parts }) => {
                        let _ = ctx.write_tx.try_send(PtyWriteJob::InputSequence { gap_ms, parts });
                    }
                    Ok(SidecarFrame::ProgramStatusReply(bytes)) => {
                        let _ = ctx.write_tx.try_send(PtyWriteJob::ProgramStatusReply(bytes));
                    }
                    Ok(SidecarFrame::Resize { rows, cols, px_w, px_h }) => {
                        let size = PtySize {
                            rows: rows.max(1),
                            cols: cols.max(1),
                            pixel_width: px_w,
                            pixel_height: px_h,
                        };
                        let (ack_tx, ack_rx) = oneshot::channel();
                        if ctx.write_tx.try_send(PtyWriteJob::Resize { size, ack: ack_tx }).is_ok() {
                            let tx = resize_res_tx.clone();
                            tokio::spawn(async move {
                                if let Ok(res) = ack_rx.await {
                                    let _ = tx.send(res);
                                }
                            });
                        } else {
                            let _ = resize_res_tx.send(Err("PTY writer queue full".into()));
                        }
                    }
                    Ok(SidecarFrame::Redraw) => {
                        let _ = ctx.write_tx.try_send(PtyWriteJob::Redraw);
                    }
                    Ok(SidecarFrame::UpdateMeta(meta_json)) => {
                        if meta_json.len() <= MAX_META_JSON_BYTES {
                            ctx.state.lock().expect("shim state poisoned").meta_json = meta_json;
                        }
                    }
                    Ok(SidecarFrame::Detach) => {
                        let _ = tokio::time::timeout(
                            IPC_WRITE_TIMEOUT,
                            write_frame_async(writer, &SidecarFrame::DetachAck),
                        )
                        .await;
                        let _ = done_tx.send(epoch);
                        return;
                    }
                    Ok(SidecarFrame::Close { grace_ms }) => {
                        let rx = trigger_independent_close(
                            ctx.state.clone(),
                            ctx.child_pid,
                            ctx.child_killer.clone(),
                            ctx.master_holder.clone(),
                            ctx.exit_notify.clone(),
                            ctx.eof_notify.clone(),
                            grace_ms,
                        );
                        let exit = rx.await.unwrap_or(ShimExit {
                            code: Some(1),
                            signal: None,
                        });
                        let _ = tokio::time::timeout(
                            IPC_WRITE_TIMEOUT,
                            write_frame_async(writer, &SidecarFrame::Exit(exit)),
                        )
                        .await;
                        if let Some(tx) = ctx.shutdown_tx.lock().expect("shutdown tx poisoned").take() {
                            let _ = tx.send(());
                        }
                        let _ = done_tx.send(epoch);
                        return;
                    }
                    Ok(_) => {}
                    Err(_) => {
                        let _ = done_tx.send(epoch);
                        return;
                    }
                }
            }
            _ = ring_wait => {}
            _ = exit_wait => {}
            _ = eof_wait => {}
            _ = meta_wait => {
                let (fg_pgrp, echo) = {
                    let g = ctx.state.lock().expect("shim state poisoned");
                    (g.fg_pgrp, g.echo)
                };
                if tokio::time::timeout(
                    IPC_WRITE_TIMEOUT,
                    write_frame_async(writer, &SidecarFrame::PtyMeta { fg_pgrp, echo }),
                )
                .await
                .is_err()
                {
                    let _ = done_tx.send(epoch);
                    return;
                }
            }
            _ = meta_tick.tick() => {
                #[cfg(unix)]
                if let Some(fd) = ctx.master_fd.as_deref() {
                    use std::os::fd::AsFd;
                    let fg = chan_library::terminal_sessions::pty_foreground_pgrp(fd.as_fd());
                    let echo = Some(chan_library::terminal_sessions::pty_echoes_query(fd.as_fd()));
                    let changed = {
                        let mut g = ctx.state.lock().expect("shim state poisoned");
                        if g.fg_pgrp != fg || g.echo != echo {
                            g.fg_pgrp = fg;
                            g.echo = echo;
                            true
                        } else {
                            false
                        }
                    };
                    if changed
                        && tokio::time::timeout(
                            IPC_WRITE_TIMEOUT,
                            write_frame_async(writer, &SidecarFrame::PtyMeta { fg_pgrp: fg, echo }),
                        )
                        .await
                        .is_err()
                    {
                        let _ = done_tx.send(epoch);
                        return;
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Devserver & CLI sidecar client helpers
// ---------------------------------------------------------------------------

/// Spawn a detached `chan __pty-shim` process, send `SpawnSpec` over stdin, and
/// wait for `ShimReady` on stdout.
pub fn spawn_shim_process(exe: &Path, spec: &SpawnSpec) -> Result<ShimReady> {
    let mut cmd = Command::new(exe);
    cmd.arg(PTY_SHIM_SUBCOMMAND)
        .current_dir(neutral_shim_cwd())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Scrub inherited ARGV0 / CHAN_* session variables so Windows desktop alias
    // shims and parent terminal state never alter `__pty-shim` dispatch.
    cmd.env_remove("ARGV0");
    cmd.env_remove("CHAN_TUNNEL_TOKEN");
    cmd.env_remove("CHAN_DEVSERVER_TOKEN");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    let mut child = chan_workspace::daemon_lock::spawn_without_inheriting_stdio(&mut cmd)
        .with_context(|| format!("spawning `{}` {PTY_SHIM_SUBCOMMAND}", exe.display()))?;

    {
        let mut stdin = child.stdin.take().context("taking __pty-shim stdin pipe")?;
        write_bootstrap_json(&mut stdin, spec).context("writing SpawnSpec to __pty-shim stdin")?;
    }

    let mut stdout = child
        .stdout
        .take()
        .context("taking __pty-shim stdout pipe")?;
    let ready: ShimReady = read_bootstrap_json(&mut stdout)
        .context("reading ShimReady acknowledgement from __pty-shim stdout")?;
    drop(stdout);
    // Do not wait on `child`: it intentionally outlives this devserver across
    // restarts. Detach the handle (on Unix init/subreaper reaps it on exit; on
    // Windows dropping Child closes the handle without terminating the process).
    match ready {
        ShimReady::Ok { .. } => Ok(ready),
        ShimReady::Err { message } => {
            let _ = child.wait();
            bail!("__pty-shim startup failed: {message}");
        }
    }
}

enum ClientStream {
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
    #[cfg(windows)]
    Windows(tokio::net::windows::named_pipe::NamedPipeClient),
}

async fn connect_verified_client(endpoint: &str) -> Result<ClientStream> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let path = Path::new(endpoint);
        let meta = std::fs::symlink_metadata(path)
            .with_context(|| format!("stat sidecar socket {endpoint}"))?;
        let my_uid = rustix::process::geteuid().as_raw();
        if meta.uid() != my_uid {
            bail!(
                "refusing sidecar socket {endpoint} owned by uid {} (expected {my_uid})",
                meta.uid()
            );
        }
        let stream = tokio::time::timeout(
            CLIENT_CONNECT_TIMEOUT,
            tokio::net::UnixStream::connect(path),
        )
        .await
        .with_context(|| format!("timed out connecting to sidecar socket {endpoint}"))?
        .with_context(|| format!("connecting to sidecar socket {endpoint}"))?;
        let peer = stream
            .peer_cred()
            .with_context(|| format!("checking peer cred on {endpoint}"))?;
        if peer.uid() != my_uid {
            bail!(
                "refusing sidecar peer uid {} on {endpoint} (expected {my_uid})",
                peer.uid()
            );
        }
        Ok(ClientStream::Unix(stream))
    }
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;
        let my_sid =
            chan_winpipe::current_account_sid().context("reading current Windows account SID")?;
        let deadline = Instant::now() + CLIENT_CONNECT_TIMEOUT;
        let client = loop {
            match ClientOptions::new().open(endpoint) {
                Ok(client) => break client,
                Err(err) if err.raw_os_error() == Some(231) && Instant::now() < deadline => {
                    // ERROR_PIPE_BUSY: wait briefly for standby instance.
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("opening sidecar named pipe {endpoint}"));
                }
            }
        };
        let owner_sid = chan_winpipe::pipe_owner_sid(&client)
            .with_context(|| format!("checking owner SID of sidecar pipe {endpoint}"))?;
        if owner_sid != my_sid {
            bail!("refusing sidecar pipe {endpoint} owned by SID {owner_sid} (expected {my_sid})");
        }
        Ok(ClientStream::Windows(client))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = endpoint;
        bail!("sidecar client transport is unsupported on this platform");
    }
}

async fn read_client_raw(stream: &mut ClientStream) -> io::Result<(u8, Vec<u8>)> {
    match stream {
        #[cfg(unix)]
        ClientStream::Unix(s) => read_raw_frame_async(s).await,
        #[cfg(windows)]
        ClientStream::Windows(s) => read_raw_frame_async(s).await,
    }
}

async fn write_client_frame(stream: &mut ClientStream, frame: &SidecarFrame) -> io::Result<()> {
    match stream {
        #[cfg(unix)]
        ClientStream::Unix(s) => write_frame_async(s, frame).await,
        #[cfg(windows)]
        ClientStream::Windows(s) => write_frame_async(s, frame).await,
    }
}

/// Probe an endpoint's authenticated `Hello` frame (used by startup discovery
/// and orphan inspection).
pub async fn probe_endpoint_hello(endpoint: &str) -> Result<HelloFrame> {
    let mut stream = connect_verified_client(endpoint).await?;
    let (tag, payload) =
        tokio::time::timeout(CLIENT_HANDSHAKE_TIMEOUT, read_client_raw(&mut stream))
            .await
            .with_context(|| format!("timed out reading Hello from {endpoint}"))?
            .with_context(|| format!("reading Hello from {endpoint}"))?;
    if tag != TAG_HELLO {
        bail!("expected Hello (0x01) from {endpoint}, got 0x{tag:02x}");
    }
    match decode_frame(tag, &payload)? {
        SidecarFrame::Hello(hello) => Ok(hello),
        _ => unreachable!(),
    }
}

/// Connect to `endpoint`, verify peer credentials and frozen `HelloPrefix`
/// identity (without requiring protocol version equality or `Attach`), send
/// frozen `0x0E Close { grace_ms }`, and wait for `0x0F Exit`.
pub async fn probe_and_close_endpoint(
    endpoint: &str,
    expected_library_id: &str,
    expected_incarnation: Option<&str>,
    grace_ms: u32,
) -> Result<Option<ShimExit>> {
    let mut stream = connect_verified_client(endpoint).await?;
    let (tag, payload) =
        tokio::time::timeout(CLIENT_HANDSHAKE_TIMEOUT, read_client_raw(&mut stream))
            .await
            .with_context(|| format!("timed out reading Hello prefix from {endpoint}"))?
            .with_context(|| format!("reading Hello prefix from {endpoint}"))?;
    if tag != TAG_HELLO {
        bail!("expected Hello (0x01) from {endpoint}, got 0x{tag:02x}");
    }
    let (prefix, _) = decode_hello_prefix(&payload)
        .with_context(|| format!("decoding frozen Hello prefix from {endpoint}"))?;
    if prefix.library_id != expected_library_id {
        bail!(
            "sidecar {endpoint} belongs to library {}, expected {expected_library_id}",
            prefix.library_id
        );
    }
    if let Some(inc) = expected_incarnation {
        if prefix.incarnation != inc {
            bail!(
                "sidecar {endpoint} incarnation {} != expected {inc}",
                prefix.incarnation
            );
        }
    }
    write_client_frame(&mut stream, &SidecarFrame::Close { grace_ms })
        .await
        .with_context(|| format!("sending Close to {endpoint}"))?;
    let wait = Duration::from_millis(u64::from(grace_ms)).saturating_add(Duration::from_secs(3));
    match tokio::time::timeout(wait, read_client_raw(&mut stream)).await {
        Ok(Ok((tag, payload))) => match decode_frame(tag, &payload) {
            Ok(SidecarFrame::Exit(exit)) => Ok(Some(exit)),
            _ => Ok(None),
        },
        _ => Ok(None),
    }
}

/// Connect to a live shim at `endpoint`, verify `expected` identity, send
/// `Attach { version, epoch, since_pty_seq }`, and start the background async
/// bridge pumping `SidecarCommand` / `SidecarEvent`.
///
/// Safe to call from any thread — including a Tokio `multi_thread` worker
/// (uses `block_in_place` so the spawned task never gets trapped in the
/// caller's unstealable LIFO slot) or a `current_thread` test runtime (falls
/// back to a dedicated single-thread client runtime).
pub fn connect_and_attach_blocking(
    rt_handle: &tokio::runtime::Handle,
    endpoint: &str,
    expected: &SidecarExpectedIdentity,
    epoch: u64,
    since_pty_seq: u64,
) -> Result<(SidecarConnection, HelloFrame)> {
    let endpoint_owned = endpoint.to_string();
    let expected_owned = expected.clone();
    let (init_tx, init_rx) =
        std::sync::mpsc::sync_channel::<Result<(SidecarConnection, HelloFrame)>>(1);

    let client_future = async move {
        let res = async {
            let mut stream = connect_verified_client(&endpoint_owned).await?;
            let (tag, payload) =
                tokio::time::timeout(CLIENT_HANDSHAKE_TIMEOUT, read_client_raw(&mut stream))
                    .await
                    .with_context(|| format!("timed out reading Hello from {endpoint_owned}"))?
                    .with_context(|| format!("reading Hello from {endpoint_owned}"))?;
            if tag != TAG_HELLO {
                bail!("expected Hello from {endpoint_owned}, got 0x{tag:02x}");
            }
            let SidecarFrame::Hello(hello) = decode_frame(tag, &payload)? else {
                unreachable!()
            };
            if hello.prefix.version != SIDECAR_PROTOCOL_VERSION {
                bail!(
                    "sidecar protocol version mismatch: got {}, expected {SIDECAR_PROTOCOL_VERSION}",
                    hello.prefix.version
                );
            }
            if hello.prefix.library_id != expected_owned.library_id {
                bail!(
                    "sidecar library_id mismatch: got {}, expected {}",
                    hello.prefix.library_id,
                    expected_owned.library_id
                );
            }
            if let Some(ref tid) = expected_owned.tenant_id {
                if &hello.prefix.tenant_id != tid {
                    bail!(
                        "sidecar tenant_id mismatch: got {}, expected {tid}",
                        hello.prefix.tenant_id
                    );
                }
            }
            if let Some(ref sid) = expected_owned.session_id {
                if &hello.prefix.session_id != sid {
                    bail!(
                        "sidecar session_id mismatch: got {}, expected {sid}",
                        hello.prefix.session_id
                    );
                }
            }
            if let Some(ref inc) = expected_owned.incarnation {
                if &hello.prefix.incarnation != inc {
                    bail!(
                        "sidecar incarnation mismatch: got {}, expected {inc}",
                        hello.prefix.incarnation
                    );
                }
            }
            write_client_frame(
                &mut stream,
                &SidecarFrame::Attach {
                    version: SIDECAR_PROTOCOL_VERSION,
                    epoch,
                    since_pty_seq,
                },
            )
            .await
            .with_context(|| format!("sending Attach to {endpoint_owned}"))?;
            Ok((stream, hello))
        }
        .await;

        let (stream, hello) = match res {
            Ok(ok) => ok,
            Err(err) => {
                let _ = init_tx.send(Err(err));
                return;
            }
        };

        let (cmd_tx, cmd_rx) = std::sync::mpsc::sync_channel::<SidecarCommand>(128);
        let (event_tx, event_rx) = std::sync::mpsc::channel::<SidecarEvent>();
        let retired = Arc::new(AtomicBool::new(false));
        let conn = SidecarConnection {
            incarnation: hello.prefix.incarnation.clone(),
            endpoint: endpoint_owned.clone(),
            shim_pid: hello.prefix.shim_pid,
            shim_creation_time: hello.prefix.shim_creation_time,
            child_pid: hello.body.child_pid,
            child_creation_time: hello.body.child_creation_time,
            size: PtySize {
                rows: hello.body.rows.max(1),
                cols: hello.body.cols.max(1),
                pixel_width: hello.body.px_w,
                pixel_height: hello.body.px_h,
            },
            initial_pty_seq: since_pty_seq,
            initial_fg_pgrp: hello.body.fg_pgrp,
            initial_echo: hello.body.echo,
            cmd_tx,
            event_rx,
            retired: retired.clone(),
        };
        if init_tx.send(Ok((conn, hello))).is_err() {
            return;
        }

        // Bridge sync mpsc command receiver into async channel on a dedicated
        // blocking bridge task so we never block tokio workers.
        let (async_cmd_tx, async_cmd_rx) = tokio::sync::mpsc::channel::<SidecarCommand>(128);
        std::thread::Builder::new()
            .name("sidecar-cmd-bridge".into())
            .spawn(move || {
                for cmd in cmd_rx {
                    if async_cmd_tx.blocking_send(cmd).is_err() {
                        break;
                    }
                }
            })
            .ok();

        match stream {
            #[cfg(unix)]
            ClientStream::Unix(s) => {
                let (r, w) = tokio::io::split(s);
                pump_client_stream(r, w, async_cmd_rx, event_tx, retired).await;
            }
            #[cfg(windows)]
            ClientStream::Windows(s) => {
                let (r, w) = tokio::io::split(s);
                pump_client_stream(r, w, async_cmd_rx, event_tx, retired).await;
            }
        }
    };

    let wait_budget = CLIENT_CONNECT_TIMEOUT + CLIENT_HANDSHAKE_TIMEOUT;
    if rt_handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
        if tokio::runtime::Handle::try_current()
            .is_ok_and(|cur| cur.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        {
            return tokio::task::block_in_place(|| {
                rt_handle.spawn(client_future);
                init_rx
                    .recv_timeout(wait_budget)
                    .context("timed out waiting for sidecar attach")?
            });
        }
        rt_handle.spawn(client_future);
    } else {
        std::thread::Builder::new()
            .name("sidecar-client-rt".into())
            .spawn(move || {
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    rt.block_on(client_future);
                }
            })
            .context("spawning sidecar client runtime thread")?;
    }

    init_rx
        .recv_timeout(wait_budget)
        .context("timed out waiting for sidecar attach")?
}

async fn pump_client_stream<R, W>(
    mut reader: R,
    mut writer: W,
    mut cmd_rx: tokio::sync::mpsc::Receiver<SidecarCommand>,
    event_tx: std::sync::mpsc::Sender<SidecarEvent>,
    retired: Arc<AtomicBool>,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut pending_detach: Option<std::sync::mpsc::SyncSender<()>> = None;
    let mut pending_close: Option<std::sync::mpsc::SyncSender<Option<ShimExit>>> = None;

    loop {
        tokio::select! {
            frame = read_frame_async(&mut reader) => {
                match frame {
                    Ok(SidecarFrame::Replay { pty_seq_start, bytes }) => {
                        let _ = event_tx.send(SidecarEvent::ReplayChunk { pty_seq_start, bytes });
                    }
                    Ok(SidecarFrame::ReplayEnd { pty_seq_end, lossy, alt_screen, private_modes }) => {
                        let _ = event_tx.send(SidecarEvent::ReplayEnd {
                            pty_seq_end,
                            lossy,
                            alt_screen,
                            private_modes,
                        });
                    }
                    Ok(SidecarFrame::Output { pty_seq_start, bytes }) => {
                        let _ = event_tx.send(SidecarEvent::Output { pty_seq_start, bytes });
                    }
                    Ok(SidecarFrame::PtyMeta { fg_pgrp, echo }) => {
                        let _ = event_tx.send(SidecarEvent::PtyMeta { fg_pgrp, echo });
                    }
                    Ok(SidecarFrame::ResizeAck { rows, cols, px_w, px_h }) => {
                        let _ = event_tx.send(SidecarEvent::ResizeApplied(PtySize {
                            rows,
                            cols,
                            pixel_width: px_w,
                            pixel_height: px_h,
                        }));
                    }
                    Ok(SidecarFrame::DetachAck) => {
                        if let Some(ack) = pending_detach.take() {
                            let _ = ack.send(());
                        }
                        break;
                    }
                    Ok(SidecarFrame::Exit(exit)) => {
                        retired.store(true, Ordering::Release);
                        if let Some(done) = pending_close.take() {
                            let _ = done.send(Some(exit.clone()));
                        }
                        let _ = event_tx.send(SidecarEvent::Exit(exit));
                        break;
                    }
                    Ok(SidecarFrame::Error { code, message }) => {
                        if code == ERR_LAPPED {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&message) {
                                let pty_seq_end = v["pty_seq_end"].as_u64().unwrap_or(0);
                                let alt_screen = v["alt_screen"].as_bool().unwrap_or(false);
                                let private_modes = v["private_modes"]
                                    .as_array()
                                    .map(|a| {
                                        a.iter()
                                            .filter_map(|n| n.as_u64().and_then(|v| u16::try_from(v).ok()))
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                let _ = event_tx.send(SidecarEvent::Lapped {
                                    pty_seq_end,
                                    alt_screen,
                                    private_modes,
                                });
                            }
                        } else if code == ERR_RESIZE_FAILED {
                            let _ = event_tx.send(SidecarEvent::ResizeError(message));
                        } else {
                            let _ = event_tx.send(SidecarEvent::Disconnected(format!(
                                "shim error {code}: {message}"
                            )));
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(err) => {
                        if let Some(ack) = pending_detach.take() {
                            let _ = ack.send(());
                        }
                        if let Some(done) = pending_close.take() {
                            let _ = done.send(None);
                        }
                        let _ = event_tx.send(SidecarEvent::Disconnected(err.to_string()));
                        break;
                    }
                }
            }
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                let frame = match cmd {
                    SidecarCommand::Input(data) => SidecarFrame::Input(data),
                    SidecarCommand::InputSequence { parts, gap } => SidecarFrame::InputSequence {
                        gap_ms: u32::try_from(gap.as_millis()).unwrap_or(u32::MAX),
                        parts,
                    },
                    SidecarCommand::ProgramStatusReply(bytes) => SidecarFrame::ProgramStatusReply(bytes),
                    SidecarCommand::Resize(size) => SidecarFrame::Resize {
                        rows: size.rows,
                        cols: size.cols,
                        px_w: size.pixel_width,
                        px_h: size.pixel_height,
                    },
                    SidecarCommand::Redraw => SidecarFrame::Redraw,
                    SidecarCommand::UpdateMeta(meta_json) => SidecarFrame::UpdateMeta(meta_json),
                    SidecarCommand::Detach(ack) => {
                        pending_detach = Some(ack);
                        SidecarFrame::Detach
                    }
                    SidecarCommand::Close { grace_ms, done } => {
                        pending_close = Some(done);
                        SidecarFrame::Close { grace_ms }
                    }
                };
                if write_frame_async(&mut writer, &frame).await.is_err() {
                    if let Some(ack) = pending_detach.take() {
                        let _ = ack.send(());
                    }
                    if let Some(done) = pending_close.take() {
                        let _ = done.send(None);
                    }
                    let _ = event_tx.send(SidecarEvent::Disconnected("write failed".into()));
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_spec(ring_bytes: usize) -> SpawnSpec {
        SpawnSpec {
            argv: vec!["/bin/sh".into()],
            cwd: PathBuf::from("/"),
            env: Default::default(),
            rows: 24,
            cols: 80,
            px_w: 0,
            px_h: 0,
            endpoint: "/tmp/test.sock".into(),
            library_id: "lib-test".into(),
            tenant_id: "/api/ws".into(),
            session_id: "sid-test".into(),
            incarnation: "0123456789abcdef".into(),
            ring_bytes,
            orphan_ttl_secs: DEFAULT_ORPHAN_TTL_SECS,
            exit_grace_secs: DEFAULT_EXIT_GRACE_SECS,
            initial_meta_json: "{}".into(),
        }
    }

    #[test]
    fn ring_state_tracks_lossy_wrap_vt_modes_and_lapped_cursor() {
        let mut ring = ShimRingState::new(&test_spec(MAX_DATA_CHUNK_BYTES));
        // Enable alt-screen + DECSET 2004, then flood past ring capacity so the
        // toggles are evicted from raw bytes while VtModeTracker keeps them.
        ring.append(b"\x1b[?1049h\x1b[?2004h");
        let flood = vec![b'A'; MAX_DATA_CHUNK_BYTES + 1024];
        ring.append(&flood);

        // Cursor 0 is now behind head_seq -> lossy replay with VT state intact.
        let snap = ring.snapshot_replay(0).unwrap();
        assert!(snap.lossy);
        assert!(snap.alt_screen);
        assert_eq!(snap.private_modes, vec![2004]);
        assert_eq!(snap.bytes.len(), MAX_DATA_CHUNK_BYTES);
        assert_eq!(snap.end, ring.tail_seq);

        // Cursor past tail is rejected.
        assert!(ring.snapshot_replay(ring.tail_seq + 1).is_err());

        // Reader lapping a stalled live cursor reports LiveRead::Lapped.
        match ring.read_from(0) {
            LiveRead::Lapped {
                new_cursor,
                alt_screen,
                private_modes,
            } => {
                assert_eq!(new_cursor, ring.tail_seq);
                assert!(alt_screen);
                assert_eq!(private_modes, vec![2004]);
            }
            _ => panic!("expected LiveRead::Lapped"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_locator_enforces_sun_path_budget_and_is_random() {
        let dir = tempfile::tempdir().unwrap();
        let (inc1, ep1) = allocate_incarnation_endpoint(dir.path()).unwrap();
        let (inc2, ep2) = allocate_incarnation_endpoint(dir.path()).unwrap();
        assert_ne!(inc1, inc2);
        assert_ne!(ep1, ep2);
        assert!(ep1.len() <= MAX_UNIX_SUN_PATH_BYTES, "path too long: {ep1}");
    }
}

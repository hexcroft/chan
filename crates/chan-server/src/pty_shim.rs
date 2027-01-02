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
#[cfg(any(not(windows), test))]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use chan_library::terminal_sessions::sidecar_proto::{
    decode_frame, decode_hello_prefix, encode_frame, read_bootstrap_json, read_frame_async,
    read_raw_frame_async, write_bootstrap_json, write_frame_async, FrameReader, HelloBody,
    HelloFrame, HelloPrefix, ShimExit, ShimReady, SidecarFrame, SpawnSpec, DEFAULT_EXIT_GRACE_SECS,
    DEFAULT_ORPHAN_TTL_SECS, ERR_BAD_FRAME, ERR_CLOSE_TIMEOUT, ERR_CURSOR_PAST_TAIL,
    ERR_INPUT_QUEUE_FULL, ERR_LAPPED, ERR_RESIZE_FAILED, ERR_STALE_EPOCH, ERR_UNSUPPORTED_VERSION,
    MAX_DATA_CHUNK_BYTES, MAX_META_JSON_BYTES, SIDECAR_PROTOCOL_VERSION, TAG_HELLO,
};
use chan_library::terminal_sessions::{
    SidecarCommand, SidecarConnection, SidecarControl, SidecarEvent, SidecarExpectedIdentity,
    VtModeTracker, CHAN_SPAWN_ENV_KEYS,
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
const IPC_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const PTY_META_POLL_INTERVAL: Duration = Duration::from_millis(250);
const CLIENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CLIENT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const SHIM_READY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PENDING_PTY_WRITE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PENDING_PTY_WRITE_JOBS: usize = 4096;
const MAX_INPUT_SEQUENCE_GAP_MS: u32 = 10_000;
const MAX_PENDING_STATUS_REPLIES: usize = 8;
const MAX_STATUS_REPLIES_PER_SECOND: usize = 8;
const NATURAL_EXIT_EOF_WAIT: Duration = Duration::from_millis(200);
const FINAL_EOF_DRAIN_WAIT: Duration = Duration::from_millis(500);
const CLIENT_EVENT_QUEUE_CAP: usize = 256;
const DSR_CURSOR_QUERY: &[u8] = b"\x1b[6n";
const DSR_CURSOR_REPORT: &[u8] = b"\x1b[1;1R";
const DSR_ANSWER_GRACE: Duration = Duration::from_millis(150);
#[cfg(windows)]
const WINDOWS_CLEAN_PIPE_DRAIN_WAIT: Duration = Duration::from_secs(2);

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// True when `data` contains a CSI cursor-position report (`ESC [ <row> ; <col> R`).
fn contains_cursor_position_report(data: &[u8]) -> bool {
    let mut i = 0;
    while i + 5 < data.len() {
        if data[i] == 0x1b && data[i + 1] == b'[' {
            let mut j = i + 2;
            let row_start = j;
            while j < data.len() && data[j].is_ascii_digit() {
                j += 1;
            }
            if j > row_start && j < data.len() && data[j] == b';' {
                j += 1;
                let col_start = j;
                while j < data.len() && data[j].is_ascii_digit() {
                    j += 1;
                }
                if j > col_start && j < data.len() && data[j] == b'R' {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// Single-owner DSR (`ESC [ 6 n`) fallback tracker hosted inside `__pty-shim`.
///
/// Windows ConPTY emits `ESC [ 6 n` on startup and stalls child output until
/// answered. Carrying up to 3 trailing bytes handles queries split across PTY
/// reads; an attached frontend CPR (`ESC [ row ; col R`) cancels the fallback,
/// while detached or headless sessions receive `ESC [ 1 ; 1 R` after 150 ms.
#[derive(Debug, Default)]
struct DsrFallbackTracker {
    tail: Vec<u8>,
    query_at: Option<Instant>,
    reply_at: Option<Instant>,
}

impl DsrFallbackTracker {
    fn observe_output(&mut self, bytes: &[u8], now: Instant) -> bool {
        if bytes.is_empty() {
            return false;
        }
        let mut scan = Vec::with_capacity(self.tail.len() + bytes.len());
        scan.extend_from_slice(&self.tail);
        scan.extend_from_slice(bytes);
        self.tail.clear();
        let armed = contains_subslice(&scan, DSR_CURSOR_QUERY);
        if armed {
            self.query_at = Some(now);
        }
        let keep = scan.len().min(DSR_CURSOR_QUERY.len() - 1);
        self.tail.extend_from_slice(&scan[scan.len() - keep..]);
        armed
    }

    fn observe_input(&mut self, data: &[u8], now: Instant) {
        if contains_cursor_position_report(data) {
            self.reply_at = Some(now);
            if self.query_at.is_some_and(|q| now >= q) {
                self.query_at = None;
            }
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        let q = self.query_at?;
        if self.reply_at.is_some_and(|r| r >= q) {
            return None;
        }
        Some(q + DSR_ANSWER_GRACE)
    }

    fn take_due(&mut self, now: Instant) -> Option<&'static [u8]> {
        let q = self.query_at?;
        if self.reply_at.is_some_and(|r| r >= q) {
            self.query_at = None;
            return None;
        }
        if now >= q + DSR_ANSWER_GRACE {
            self.query_at = None;
            return Some(DSR_CURSOR_REPORT);
        }
        None
    }
}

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
/// fallback dir), returning an explicit error when the OS endpoint namespace
/// cannot be listed (for example Windows `\\.\pipe\` enumeration or user SID
/// lookup failure) so stop sweeps and upgrade scans fail closed.
pub(crate) fn try_enumerate_live_endpoints(runtime_dir: &Path) -> Result<Vec<String>> {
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
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("reading sidecar runtime directory {}", dir.display())
                    });
                }
            };
            for entry in entries {
                let entry = entry.with_context(|| {
                    format!(
                        "reading sidecar runtime directory entry in {}",
                        dir.display()
                    )
                })?;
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
        Ok(out)
    }
    #[cfg(windows)]
    {
        let _ = runtime_dir;
        let sid_hash = windows_user_sid_hash()
            .context("computing current user SID hash for Windows sidecar pipe scan")?;
        let prefix = format!("chan-pty-{sid_hash}-");
        let entries = std::fs::read_dir(r"\\.\pipe\")
            .context(r"enumerating Windows named pipes under \\.\pipe\")?;
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.context(r"reading Windows named pipe entry under \\.\pipe\")?;
            let name = entry.file_name();
            if let Some(name_str) = name.to_str() {
                if name_str.starts_with(&prefix) {
                    out.push(format!(r"\\.\pipe\{name_str}"));
                }
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = runtime_dir;
        Ok(Vec::new())
    }
}

/// Best-effort wrapper over `try_enumerate_live_endpoints` for callers that
/// only need a non-failing candidate list.
pub fn enumerate_live_endpoints(runtime_dir: &Path) -> Vec<String> {
    try_enumerate_live_endpoints(runtime_dir).unwrap_or_default()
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
    dsr: DsrFallbackTracker,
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
            dsr: DsrFallbackTracker::default(),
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
                vt_tail: self.vt.pending_bytes(),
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
            vt_tail: self.vt.pending_bytes(),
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
                vt_tail: self.vt.pending_bytes(),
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
    vt_tail: Vec<u8>,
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
        vt_tail: Vec<u8>,
    },
}

enum PtyWriteJob {
    Input(Vec<u8>),
    InputSequence {
        gap_ms: u32,
        parts: Vec<Vec<u8>>,
    },
    ProgramStatusReply(Vec<u8>),
    DsrReport(&'static [u8]),
    Resize {
        size: PtySize,
        ack: tokio::sync::mpsc::UnboundedSender<std::result::Result<PtySize, String>>,
    },
    Redraw,
}

impl PtyWriteJob {
    fn byte_len(&self) -> usize {
        match self {
            Self::Input(data) | Self::ProgramStatusReply(data) => data.len(),
            Self::InputSequence { parts, .. } => parts.iter().map(Vec::len).sum(),
            Self::DsrReport(_) | Self::Resize { .. } | Self::Redraw => 0,
        }
    }
}

struct PtyWriteBudget {
    bytes: AtomicUsize,
    jobs: AtomicUsize,
    status_replies: AtomicUsize,
}

/// Non-blocking PTY write queue with generous burst capacity (4 MiB / 4096
/// jobs) and controller-epoch fencing so normal typing/paste bursts never drop
/// frames while a wedged PTY writer can never block `Close` / `Detach` /
/// `Output` on the IPC loop, and stale writes from a superseded controller are
/// discarded before reaching the PTY master.
#[derive(Clone)]
struct PtyWriteQueue {
    tx: tokio::sync::mpsc::UnboundedSender<(u64, usize, PtyWriteJob)>,
    budget: Arc<PtyWriteBudget>,
}

impl PtyWriteQueue {
    fn new() -> (
        Self,
        tokio::sync::mpsc::UnboundedReceiver<(u64, usize, PtyWriteJob)>,
        Arc<PtyWriteBudget>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let budget = Arc::new(PtyWriteBudget {
            bytes: AtomicUsize::new(0),
            jobs: AtomicUsize::new(0),
            status_replies: AtomicUsize::new(0),
        });
        (
            Self {
                tx,
                budget: budget.clone(),
            },
            rx,
            budget,
        )
    }

    fn enqueue(&self, epoch: u64, job: PtyWriteJob) -> bool {
        let is_status_reply = matches!(job, PtyWriteJob::ProgramStatusReply(_));
        if is_status_reply {
            let prev_status = self.budget.status_replies.fetch_add(1, Ordering::AcqRel);
            if prev_status >= MAX_PENDING_STATUS_REPLIES {
                self.budget.status_replies.fetch_sub(1, Ordering::AcqRel);
                return false;
            }
        }
        let payload_bytes = job.byte_len();
        let is_control = matches!(
            job,
            PtyWriteJob::DsrReport(_) | PtyWriteJob::Resize { .. } | PtyWriteJob::Redraw
        );
        let prev_jobs = self.budget.jobs.fetch_add(1, Ordering::AcqRel);
        let prev_bytes = self.budget.bytes.fetch_add(payload_bytes, Ordering::AcqRel);
        let over_limit = if is_control {
            prev_jobs >= MAX_PENDING_PTY_WRITE_JOBS * 2
        } else {
            prev_jobs >= MAX_PENDING_PTY_WRITE_JOBS
                || prev_bytes.saturating_add(payload_bytes) > MAX_PENDING_PTY_WRITE_BYTES
        };
        if over_limit || self.tx.send((epoch, payload_bytes, job)).is_err() {
            self.budget.jobs.fetch_sub(1, Ordering::AcqRel);
            self.budget.bytes.fetch_sub(payload_bytes, Ordering::AcqRel);
            if is_status_reply {
                self.budget.status_replies.fetch_sub(1, Ordering::AcqRel);
            }
            return false;
        }
        true
    }

    fn is_empty(&self) -> bool {
        self.budget.jobs.load(Ordering::Acquire) == 0
            && self.budget.bytes.load(Ordering::Acquire) == 0
    }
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
                chan_workspace::daemon_lock::redirect_stdio_to_null();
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
    dsr_notify: Arc<Notify>,
    exit_notify: Arc<Notify>,
    eof_notify: Arc<Notify>,
    active_epoch: Arc<AtomicU64>,
    write_tx: PtyWriteQueue,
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
            chan_shell::ensure_control_socket_dir(parent)
                .with_context(|| format!("ensuring owner-only socket dir {}", parent.display()))?;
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

    let size = PtySize {
        rows: spec.rows.max(1),
        cols: spec.cols.max(1),
        pixel_width: spec.px_w,
        pixel_height: spec.px_h,
    };
    let pty_system = native_pty_system();
    let pair =
        chan_library::terminal_sessions::openpty_absorbing_transient_refusal(&*pty_system, size)
            .context("opening sidecar PTY")?;

    // Empty argv represents the user's default login shell (`CommandBuilder::new_default_prog()`),
    // matching direct PTY spawns when no explicit profile/command is configured.
    let mut cmd = if spec.argv.is_empty() {
        CommandBuilder::new_default_prog()
    } else {
        CommandBuilder::from_argv(spec.argv.iter().map(Into::into).collect())
    };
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
    let dsr_notify = Arc::new(Notify::new());
    let exit_notify = Arc::new(Notify::new());
    let eof_notify = Arc::new(Notify::new());
    let active_epoch = Arc::new(AtomicU64::new(0));
    let (write_tx, mut write_rx, write_budget) = PtyWriteQueue::new();

    // 1. Dedicated std blocking PTY reader: never writes to IPC sockets/pipes.
    {
        let state = state.clone();
        let ring_notify = ring_notify.clone();
        let meta_notify = meta_notify.clone();
        let dsr_notify = dsr_notify.clone();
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
                            let dsr_armed;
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
                                dsr_armed = guard.dsr.observe_output(&buf[..n], Instant::now());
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
                            if dsr_armed {
                                dsr_notify.notify_waiters();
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
        let active_epoch_writer = active_epoch.clone();
        #[cfg(unix)]
        let master_fd_writer = master_fd.clone();
        std::thread::Builder::new()
            .name("pty-shim-writer".into())
            .spawn(move || {
                let mut status_written: VecDeque<Instant> = VecDeque::new();
                while let Some((job_epoch, payload_bytes, job)) = write_rx.blocking_recv() {
                    let is_status_reply = matches!(job, PtyWriteJob::ProgramStatusReply(_));
                    write_budget.jobs.fetch_sub(1, Ordering::AcqRel);
                    write_budget
                        .bytes
                        .fetch_sub(payload_bytes, Ordering::AcqRel);
                    // Shim-owned DSR fallback answers run regardless of
                    // controller epoch (including while spawning or detached),
                    // gated only by the destructive input fence.
                    if let PtyWriteJob::DsrReport(report) = job {
                        if !state.lock().expect("shim state poisoned").input_fenced {
                            if let Err(err) = writer.write_all(report).and_then(|()| writer.flush())
                            {
                                tracing::debug!(%err, "__pty-shim DSR report write failed");
                            }
                        }
                        continue;
                    }
                    // Discard stale queued work belonging to a superseded controller.
                    if job_epoch != active_epoch_writer.load(Ordering::Acquire) {
                        if is_status_reply {
                            write_budget.status_replies.fetch_sub(1, Ordering::AcqRel);
                        }
                        continue;
                    }
                    match job {
                        PtyWriteJob::DsrReport(_) => unreachable!(),
                        PtyWriteJob::Input(data) => {
                            if state.lock().expect("shim state poisoned").input_fenced {
                                continue;
                            }
                            if let Err(err) = writer.write_all(&data).and_then(|()| writer.flush())
                            {
                                tracing::debug!(%err, "__pty-shim Input write failed");
                            }
                        }
                        PtyWriteJob::InputSequence { gap_ms, parts } => {
                            let capped_gap = gap_ms.min(MAX_INPUT_SEQUENCE_GAP_MS);
                            for (idx, part) in parts.into_iter().enumerate() {
                                if state.lock().expect("shim state poisoned").input_fenced
                                    || job_epoch != active_epoch_writer.load(Ordering::Acquire)
                                {
                                    break;
                                }
                                if idx > 0 && capped_gap > 0 {
                                    std::thread::sleep(Duration::from_millis(u64::from(
                                        capped_gap,
                                    )));
                                    // Re-check input fence and active epoch after sleeping.
                                    if state.lock().expect("shim state poisoned").input_fenced
                                        || job_epoch != active_epoch_writer.load(Ordering::Acquire)
                                    {
                                        break;
                                    }
                                }
                                if let Err(err) =
                                    writer.write_all(&part).and_then(|()| writer.flush())
                                {
                                    tracing::debug!(%err, "__pty-shim InputSequence write failed");
                                    break;
                                }
                            }
                        }
                        PtyWriteJob::ProgramStatusReply(bytes) => {
                            // Keep the pending status reply slot occupied until write completion
                            // and enforce MAX_STATUS_REPLIES_PER_SECOND at completion time.
                            let now = Instant::now();
                            while status_written.front().is_some_and(|time| {
                                now.saturating_duration_since(*time) >= Duration::from_secs(1)
                            }) {
                                status_written.pop_front();
                            }
                            if !state.lock().expect("shim state poisoned").input_fenced
                                && status_written.len() < MAX_STATUS_REPLIES_PER_SECOND
                            {
                                #[cfg(unix)]
                                let echoes = master_fd_writer.as_deref().is_some_and(|fd| {
                                    use std::os::fd::AsFd;
                                    chan_library::terminal_sessions::pty_echoes_query(fd.as_fd())
                                });
                                #[cfg(not(unix))]
                                let echoes = false;
                                if !echoes
                                    && writer
                                        .write_all(&bytes)
                                        .and_then(|()| writer.flush())
                                        .is_ok()
                                {
                                    status_written.push_back(Instant::now());
                                }
                            }
                            write_budget.status_replies.fetch_sub(1, Ordering::AcqRel);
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

    // 3. Dedicated child waiter: observes child exit independently of PTY EOF,
    //    preserves portable Unix signals, and initiates off-thread MasterPty
    //    teardown after a brief flush window so retained slaves or Windows
    //    ConPTY cannot hang EOF indefinitely.
    {
        let state = state.clone();
        let exit_notify = exit_notify.clone();
        let master_holder_waiter = master_holder.clone();
        std::thread::Builder::new()
            .name("pty-shim-waiter".into())
            .spawn(move || {
                let exit = match child.wait() {
                    Ok(status) => {
                        if let Some(sig) = status.signal() {
                            ShimExit {
                                code: None,
                                signal: None,
                                signal_name: Some(sig.to_string()),
                            }
                        } else {
                            ShimExit {
                                code: i32::try_from(status.exit_code()).ok(),
                                signal: None,
                                signal_name: None,
                            }
                        }
                    }
                    Err(_) => ShimExit {
                        code: None,
                        signal: None,
                        signal_name: None,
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

                // Allow final buffered output to flush cleanly, then drop
                // MasterPty off-thread so a background child holding the slave
                // or Windows ConPTY cannot keep the PTY reader open forever.
                let flush_deadline = Instant::now() + NATURAL_EXIT_EOF_WAIT;
                while Instant::now() < flush_deadline {
                    if state.lock().expect("shim state poisoned").reader_eof {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if !state.lock().expect("shim state poisoned").reader_eof {
                    if let Some(master) = master_holder_waiter
                        .lock()
                        .expect("master holder poisoned")
                        .take()
                    {
                        let _ = std::thread::Builder::new()
                            .name("pty-shim-master-drop".into())
                            .spawn(move || drop(master));
                    }
                }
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
        dsr_notify,
        exit_notify,
        eof_notify,
        active_epoch,
        write_tx,
        master_holder,
        #[cfg(unix)]
        master_fd,
        child_killer: Arc::new(Mutex::new(Some(killer))),
    };
    Ok((ready, runtime))
}

/// Trigger independent termination without ever queuing behind blocked PTY
/// writes: fence input, escalate HUP/TERM -> KILL on Unix (or drop MasterPty on
/// a dedicated thread while reader drains + kill child on Windows), wait bounded
/// for child exit + reader EOF, and return `Some(exit)` only when real exit was
/// observed (`None` on timeout so drain reports lingering rather than
/// fabricating `Exit(1)`).
#[allow(clippy::too_many_arguments)]
fn trigger_independent_close(
    state: Arc<Mutex<ShimRingState>>,
    child_pid: Option<u32>,
    child_creation_time: u64,
    child_killer: Arc<Mutex<Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>>>,
    master_holder: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    exit_notify: Arc<Notify>,
    eof_notify: Arc<Notify>,
    grace_ms: u32,
) -> oneshot::Receiver<Option<ShimExit>> {
    let (tx, rx) = oneshot::channel();
    let grace = Duration::from_millis(u64::from(grace_ms.clamp(100, 10_000)));
    let already_closing = {
        let mut guard = state.lock().expect("shim state poisoned");
        guard.input_fenced = true;
        if guard.exited.is_some() {
            // Even when the child already exited, still fall through to bounded
            // reader EOF wait below so final ring bytes flush before Exit.
            true
        } else if guard.closing {
            true
        } else {
            guard.closing = true;
            false
        }
    };

    if !already_closing {
        // Spawn termination escalation on a detached OS thread so it never
        // stalls the tokio reactor or blocked PTY writes.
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

                let still_live_target = |pid: u32| -> bool {
                    if state_bg
                        .lock()
                        .expect("shim state poisoned")
                        .exited
                        .is_some()
                    {
                        return false;
                    }
                    if child_creation_time != 0 {
                        if let Some(cur) = chan_workspace::daemon_lock::process_creation_time(pid) {
                            if cur != child_creation_time {
                                return false;
                            }
                        }
                    }
                    true
                };

                #[cfg(unix)]
                if let Some(pid) = child_pid {
                    if still_live_target(pid) {
                        if let Some(p) = i32::try_from(pid)
                            .ok()
                            .and_then(rustix::process::Pid::from_raw)
                        {
                            let _ = rustix::process::kill_process_group(
                                p,
                                rustix::process::Signal::HUP,
                            );
                            let _ = rustix::process::kill_process_group(
                                p,
                                rustix::process::Signal::TERM,
                            );
                            let _ = rustix::process::kill_process(p, rustix::process::Signal::TERM);
                        }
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
                if let Some(pid) = child_pid {
                    if still_live_target(pid) {
                        if let Some(p) = i32::try_from(pid)
                            .ok()
                            .and_then(rustix::process::Pid::from_raw)
                        {
                            let _ = rustix::process::kill_process_group(
                                p,
                                rustix::process::Signal::KILL,
                            );
                            let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
                        }
                    }
                }
                if state_bg
                    .lock()
                    .expect("shim state poisoned")
                    .exited
                    .is_none()
                {
                    let killed = child_killer
                        .lock()
                        .expect("child killer poisoned")
                        .take()
                        .is_some_and(|mut killer| killer.kill().is_ok());
                    #[cfg(windows)]
                    if !killed {
                        if let Some(pid) = child_pid {
                            if still_live_target(pid) {
                                let _ = chan_workspace::daemon_lock::signal_terminate(pid);
                            }
                        }
                    }
                    #[cfg(not(windows))]
                    let _ = killed;
                }
            })
            .ok();
    }

    tokio::spawn(async move {
        let exit_deadline = Instant::now() + grace + Duration::from_secs(2);
        let exit = loop {
            let notified = exit_notify.notified();
            if let Some(exit) = state.lock().expect("shim state poisoned").exited.clone() {
                break Some(exit);
            }
            let remaining = exit_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || tokio::time::timeout(remaining, notified).await.is_err() {
                break None;
            }
        };
        if exit.is_some() {
            // Bounded final reader drain after child exit.
            let eof_deadline = Instant::now() + FINAL_EOF_DRAIN_WAIT;
            while !state.lock().expect("shim state poisoned").reader_eof {
                let notified = eof_notify.notified();
                let remaining = eof_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() || tokio::time::timeout(remaining, notified).await.is_err() {
                    break;
                }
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
            if let Err(err) = next.connect().await {
                // Disconnect and replace the broken instance so a failed or
                // aborted client connect never wedges the accept loop until
                // orphan TTL expires.
                let _ = next.disconnect();
                let mut opts = ServerOptions::new();
                opts.first_pipe_instance(false).reject_remote_clients(true);
                if let Ok(fresh) = chan_winpipe::create_owner_only(&opts, pipe_name.as_str()) {
                    *next = fresh;
                }
                return Err(err);
            }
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
            // Register notifications BEFORE inspecting state so an exit or DSR
            // query racing between unlock and select! can never be missed.
            let exit_wait = self.exit_notify.notified();
            let dsr_wait = self.dsr_notify.notified();
            let (sleep_until, dsr_deadline) = {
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
                (soonest, guard.dsr.next_deadline())
            };

            let timer = async {
                match sleep_until {
                    Some(deadline) => {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            let dsr_timer = async {
                match dsr_deadline {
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
                _ = exit_wait => {
                    // Re-evaluate detached exit grace timer on next loop tick.
                }
                _ = dsr_wait => {
                    // Re-evaluate DSR fallback deadline on next loop tick.
                }
                _ = dsr_timer => {
                    let due = self
                        .state
                        .lock()
                        .expect("shim state poisoned")
                        .dsr
                        .take_due(Instant::now());
                    if let Some(report) = due {
                        let _ = self.write_tx.enqueue(0, PtyWriteJob::DsrReport(report));
                    }
                }
                _ = timer => {
                    // Orphan TTL or detached-exit grace expired while detached.
                    let rx = trigger_independent_close(
                        self.state.clone(),
                        self.child_pid,
                        self.child_creation_time,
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
                    let hello_meta = (hello.body.fg_pgrp, hello.body.echo);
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
                                self.child_creation_time,
                                self.child_killer.clone(),
                                self.master_holder.clone(),
                                self.exit_notify.clone(),
                                self.eof_notify.clone(),
                                grace_ms,
                            );
                            match rx.await {
                                Ok(Some(exit)) => {
                                    let ok = write_accepted_frame(
                                        &mut stream,
                                        &SidecarFrame::Exit(exit),
                                    )
                                    .await
                                    .is_ok();
                                    if ok {
                                        finish_windows_clean_terminal_stream(stream).await;
                                    }
                                    break;
                                }
                                _ => {
                                    // Re-arm the orphan TTL if a pre-Attach
                                    // Close timed out after cancelling any
                                    // active controller so the shim cannot
                                    // outlive its TTL unboundedly.
                                    detached_since = Some(Instant::now());
                                    let ok = write_accepted_frame(
                                        &mut stream,
                                        &SidecarFrame::Error {
                                            code: ERR_CLOSE_TIMEOUT,
                                            message: "child did not exit before close deadline"
                                                .into(),
                                        },
                                    )
                                    .await
                                    .is_ok();
                                    if ok {
                                        finish_windows_clean_terminal_stream(stream).await;
                                    }
                                }
                            }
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
                            self.active_epoch.store(epoch, Ordering::Release);
                            detached_since = None;
                            let (cancel_tx, cancel_rx) = oneshot::channel();
                            active = Some(ActiveController {
                                epoch,
                                cancel: cancel_tx,
                            });
                            let task_ctx = ControllerTaskCtx {
                                epoch,
                                active_epoch: self.active_epoch.clone(),
                                replay,
                                hello_meta,
                                state: self.state.clone(),
                                ring_notify: self.ring_notify.clone(),
                                meta_notify: self.meta_notify.clone(),
                                exit_notify: self.exit_notify.clone(),
                                eof_notify: self.eof_notify.clone(),
                                write_tx: self.write_tx.clone(),
                                child_pid: self.child_pid,
                                child_creation_time: self.child_creation_time,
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
    if write_accepted_frame(&mut stream, &SidecarFrame::Hello(Box::new(hello)))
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
    active_epoch: Arc<AtomicU64>,
    replay: ReplaySnapshot,
    hello_meta: (Option<u32>, Option<bool>),
    state: Arc<Mutex<ShimRingState>>,
    ring_notify: Arc<Notify>,
    meta_notify: Arc<Notify>,
    exit_notify: Arc<Notify>,
    eof_notify: Arc<Notify>,
    write_tx: PtyWriteQueue,
    child_pid: Option<u32>,
    child_creation_time: u64,
    child_killer: Arc<Mutex<Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>>>,
    master_holder: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    #[cfg(unix)]
    master_fd: Option<Arc<std::os::fd::OwnedFd>>,
    done_tx: tokio::sync::mpsc::UnboundedSender<u64>,
    shutdown_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    cancel_rx: oneshot::Receiver<()>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttachOutcome {
    /// Cleanly wrote a terminal reply (`DetachAck`, `Exit`, or close-timeout
    /// `Error`); Windows must let the client finish consuming buffered pipe
    /// bytes before tearing down the server pipe handle.
    CleanTerminalFrame,
    /// Superseded by a newer controller, aborted, or transport failed; Windows
    /// should explicitly `disconnect()` so wedged client pipe I/O fails
    /// promptly.
    AbortedOrSuperseded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AttachExit {
    outcome: AttachOutcome,
    trigger_shutdown: bool,
}

#[cfg(windows)]
async fn drain_windows_pipe_until_client_close(
    pipe: &mut tokio::net::windows::named_pipe::NamedPipeServer,
) {
    use tokio::io::AsyncReadExt;
    let mut buf = [0u8; 256];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

async fn finish_windows_clean_terminal_stream(stream: AcceptedStream) {
    #[cfg(windows)]
    {
        let AcceptedStream::Windows(mut pipe) = stream;
        let _ = tokio::time::timeout(
            WINDOWS_CLEAN_PIPE_DRAIN_WAIT,
            drain_windows_pipe_until_client_close(&mut pipe),
        )
        .await;
        drop(pipe);
    }
    #[cfg(not(windows))]
    {
        drop(stream);
    }
}

async fn run_attached_controller(stream: AcceptedStream, ctx: ControllerTaskCtx) {
    let done_tx = ctx.done_tx.clone();
    let shutdown_tx = ctx.shutdown_tx.clone();
    let active_epoch = ctx.active_epoch.clone();
    let epoch = ctx.epoch;
    let exit = match stream {
        #[cfg(unix)]
        AcceptedStream::Unix(stream) => {
            let (mut read_half, mut write_half) = tokio::io::split(stream);
            let (exit, _cancel_rx) = run_attached_io(&mut read_half, &mut write_half, ctx).await;
            exit
        }
        #[cfg(windows)]
        AcceptedStream::Windows(stream) => {
            let (mut read_half, mut write_half) = tokio::io::split(stream);
            let (exit, mut cancel_rx) = run_attached_io(&mut read_half, &mut write_half, ctx).await;
            let mut pipe = read_half.unsplit(write_half);
            match exit.outcome {
                AttachOutcome::CleanTerminalFrame => {
                    // Wait boundedly for the client to read the final buffered
                    // frame (`DetachAck` / `Exit`) and close its handle before
                    // dropping the server pipe. Calling `disconnect()` here
                    // would discard unread kernel pipe bytes. If a newer
                    // controller supersedes during the drain, disconnect
                    // immediately.
                    tokio::select! {
                        biased;
                        _ = &mut cancel_rx => {
                            let _ = pipe.disconnect();
                        }
                        _ = tokio::time::timeout(
                            WINDOWS_CLEAN_PIPE_DRAIN_WAIT,
                            drain_windows_pipe_until_client_close(&mut pipe),
                        ) => {}
                    }
                }
                AttachOutcome::AbortedOrSuperseded => {
                    // Explicitly disconnect() on supersede/error so any wedged
                    // client pipe I/O fails promptly instead of lingering.
                    let _ = pipe.disconnect();
                }
            }
            drop(pipe);
            exit
        }
    };
    if exit.trigger_shutdown && active_epoch.load(Ordering::Acquire) == epoch {
        if let Some(tx) = shutdown_tx.lock().expect("shutdown tx poisoned").take() {
            let _ = tx.send(());
        }
    }
    let _ = done_tx.send(epoch);
}

enum FrameWriteOutcome {
    Sent,
    InvalidFrame(String),
    TransportFailed,
}

async fn write_frame_checked<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &SidecarFrame,
) -> FrameWriteOutcome {
    let encoded = match encode_frame(frame) {
        Ok(buf) => buf,
        Err(err) => return FrameWriteOutcome::InvalidFrame(err.to_string()),
    };
    use tokio::io::AsyncWriteExt;
    match tokio::time::timeout(IPC_WRITE_TIMEOUT, async {
        writer.write_all(&encoded).await?;
        writer.flush().await
    })
    .await
    {
        Ok(Ok(())) => FrameWriteOutcome::Sent,
        _ => FrameWriteOutcome::TransportFailed,
    }
}

async fn write_frame_bounded<W: AsyncWrite + Unpin>(writer: &mut W, frame: &SidecarFrame) -> bool {
    matches!(
        write_frame_checked(writer, frame).await,
        FrameWriteOutcome::Sent
    )
}

enum ControlReply {
    DetachAck,
    ExitAndShutdown(Option<ShimExit>),
    ReaderClosed,
}

async fn run_attached_io<R, W>(
    reader: &mut R,
    writer: &mut W,
    mut ctx: ControllerTaskCtx,
) -> (AttachExit, oneshot::Receiver<()>)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let epoch = ctx.epoch;
    let stop_read = Arc::new(Notify::new());
    let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::unbounded_channel::<ControlReply>();
    let (resize_res_tx, mut resize_res_rx) =
        tokio::sync::mpsc::unbounded_channel::<std::result::Result<PtySize, String>>();
    let (input_err_tx, mut input_err_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    // Split reader and writer concurrently on the same task so full-duplex
    // traffic can never deadlock on a full pipe/socket buffer, and Close /
    // Detach / higher-epoch takeover can never starve behind sustained output.
    let read_state = ctx.state.clone();
    let read_write_tx = ctx.write_tx.clone();
    let read_child_pid = ctx.child_pid;
    let read_child_creation_time = ctx.child_creation_time;
    let read_child_killer = ctx.child_killer.clone();
    let read_master_holder = ctx.master_holder.clone();
    let read_exit_notify = ctx.exit_notify.clone();
    let read_eof_notify = ctx.eof_notify.clone();
    let stop_read_rx = stop_read.clone();

    let read_fut = async move {
        let mut frame_reader = FrameReader::new();
        // Once a data write hits the backlog ceiling, reject any further
        // pipelined Input / InputSequence frames until the queue drains empty
        // so chunked pastes or sequences can never develop missing middle
        // chunks or execute a trailing Enter after an earlier refusal.
        let mut input_backlog_rejected = false;
        loop {
            let incoming = tokio::select! {
                biased;
                _ = stop_read_rx.notified() => break,
                res = frame_reader.read_frame(reader) => res,
            };
            match incoming {
                Ok(SidecarFrame::Input(data)) => {
                    if input_backlog_rejected && !read_write_tx.is_empty() {
                        let _ = input_err_tx
                            .send("terminal input backlog full; retry after child reads".into());
                        continue;
                    }
                    input_backlog_rejected = false;
                    read_state
                        .lock()
                        .expect("shim state poisoned")
                        .dsr
                        .observe_input(&data, Instant::now());
                    if !read_write_tx.enqueue(epoch, PtyWriteJob::Input(data)) {
                        input_backlog_rejected = true;
                        let _ = input_err_tx
                            .send("terminal input backlog full; retry after child reads".into());
                    }
                }
                Ok(SidecarFrame::InputSequence { gap_ms, parts }) => {
                    if input_backlog_rejected && !read_write_tx.is_empty() {
                        let _ = input_err_tx
                            .send("terminal input backlog full; retry after child reads".into());
                        continue;
                    }
                    input_backlog_rejected = false;
                    {
                        let now = Instant::now();
                        let mut guard = read_state.lock().expect("shim state poisoned");
                        for part in &parts {
                            guard.dsr.observe_input(part, now);
                        }
                    }
                    if !read_write_tx.enqueue(epoch, PtyWriteJob::InputSequence { gap_ms, parts }) {
                        input_backlog_rejected = true;
                        let _ = input_err_tx
                            .send("terminal input backlog full; retry after child reads".into());
                    }
                }
                Ok(SidecarFrame::ProgramStatusReply(bytes)) => {
                    let _ = read_write_tx.enqueue(epoch, PtyWriteJob::ProgramStatusReply(bytes));
                }
                Ok(SidecarFrame::Resize {
                    rows,
                    cols,
                    px_w,
                    px_h,
                }) => {
                    let size = PtySize {
                        rows: rows.max(1),
                        cols: cols.max(1),
                        pixel_width: px_w,
                        pixel_height: px_h,
                    };
                    if !read_write_tx.enqueue(
                        epoch,
                        PtyWriteJob::Resize {
                            size,
                            ack: resize_res_tx.clone(),
                        },
                    ) {
                        let _ = resize_res_tx.send(Err("PTY writer queue full".into()));
                    }
                }
                Ok(SidecarFrame::Redraw) => {
                    let _ = read_write_tx.enqueue(epoch, PtyWriteJob::Redraw);
                }
                Ok(SidecarFrame::UpdateMeta(meta_json)) => {
                    if meta_json.len() <= MAX_META_JSON_BYTES {
                        read_state.lock().expect("shim state poisoned").meta_json = meta_json;
                    }
                }
                Ok(SidecarFrame::Detach) => {
                    let _ = ctrl_tx.send(ControlReply::DetachAck);
                    break;
                }
                Ok(SidecarFrame::Close { grace_ms }) => {
                    let rx = trigger_independent_close(
                        read_state.clone(),
                        read_child_pid,
                        read_child_creation_time,
                        read_child_killer.clone(),
                        read_master_holder.clone(),
                        read_exit_notify.clone(),
                        read_eof_notify.clone(),
                        grace_ms,
                    );
                    let exit = rx.await.ok().flatten();
                    let _ = ctrl_tx.send(ControlReply::ExitAndShutdown(exit));
                    break;
                }
                Ok(_) => {}
                Err(_) => {
                    let _ = ctrl_tx.send(ControlReply::ReaderClosed);
                    break;
                }
            }
        }
    };

    let write_state = ctx.state.clone();
    let write_ring_notify = ctx.ring_notify.clone();
    let write_meta_notify = ctx.meta_notify.clone();
    let write_exit_notify = ctx.exit_notify.clone();
    let write_eof_notify = ctx.eof_notify.clone();
    #[cfg(unix)]
    let write_master_fd = ctx.master_fd.clone();
    let replay = ctx.replay;
    let stop_read_tx = stop_read.clone();

    let write_fut = async move {
        // Flush any final unread ring bytes before sending a terminal Exit
        // frame so delayed child output before teardown is never truncated.
        async fn flush_final_output<W: AsyncWrite + Unpin>(
            writer: &mut W,
            state: &Arc<Mutex<ShimRingState>>,
            cursor: &mut u64,
        ) {
            for _ in 0..64 {
                let next_read = state
                    .lock()
                    .expect("shim state poisoned")
                    .read_from(*cursor);
                match next_read {
                    LiveRead::Chunk { start, bytes } => {
                        let len = bytes.len() as u64;
                        let frame = SidecarFrame::Output {
                            pty_seq_start: start,
                            bytes,
                        };
                        if !write_frame_bounded(writer, &frame).await {
                            break;
                        }
                        *cursor = start.saturating_add(len);
                    }
                    LiveRead::Lapped { .. } | LiveRead::CaughtUp => break,
                }
            }
        }

        async fn finish_ctrl<W: AsyncWrite + Unpin>(
            reply: ControlReply,
            writer: &mut W,
            state: &Arc<Mutex<ShimRingState>>,
            cursor: &mut u64,
        ) -> AttachExit {
            match reply {
                ControlReply::DetachAck => {
                    let ok = write_frame_bounded(writer, &SidecarFrame::DetachAck).await;
                    AttachExit {
                        outcome: if ok {
                            AttachOutcome::CleanTerminalFrame
                        } else {
                            AttachOutcome::AbortedOrSuperseded
                        },
                        trigger_shutdown: false,
                    }
                }
                ControlReply::ExitAndShutdown(Some(exit)) => {
                    flush_final_output(writer, state, cursor).await;
                    let ok = write_frame_bounded(writer, &SidecarFrame::Exit(exit)).await;
                    AttachExit {
                        outcome: if ok {
                            AttachOutcome::CleanTerminalFrame
                        } else {
                            AttachOutcome::AbortedOrSuperseded
                        },
                        trigger_shutdown: true,
                    }
                }
                ControlReply::ExitAndShutdown(None) => {
                    let ok = write_frame_bounded(
                        writer,
                        &SidecarFrame::Error {
                            code: ERR_CLOSE_TIMEOUT,
                            message: "child did not exit before close deadline".into(),
                        },
                    )
                    .await;
                    AttachExit {
                        outcome: if ok {
                            AttachOutcome::CleanTerminalFrame
                        } else {
                            AttachOutcome::AbortedOrSuperseded
                        },
                        trigger_shutdown: false,
                    }
                }
                ControlReply::ReaderClosed => AttachExit {
                    outcome: AttachOutcome::AbortedOrSuperseded,
                    trigger_shutdown: false,
                },
            }
        }

        let aborted = AttachExit {
            outcome: AttachOutcome::AbortedOrSuperseded,
            trigger_shutdown: false,
        };

        // 1. Emit bounded <=64 KiB Replay chunks followed by explicit ReplayEnd
        //    (even when replay bytes are empty), yielding to urgent Close/Detach.
        let mut seq = replay.start;
        let mut cursor = replay.end;
        for chunk in replay.bytes.chunks(MAX_DATA_CHUNK_BYTES) {
            if let Ok(reply) = ctrl_rx.try_recv() {
                let exit = finish_ctrl(reply, writer, &write_state, &mut cursor).await;
                stop_read_tx.notify_one();
                return exit;
            }
            let frame = SidecarFrame::Replay {
                pty_seq_start: seq,
                bytes: chunk.to_vec(),
            };
            if !write_frame_bounded(writer, &frame).await {
                stop_read_tx.notify_one();
                return aborted;
            }
            seq = seq.saturating_add(chunk.len() as u64);
        }
        let replay_end = SidecarFrame::ReplayEnd {
            pty_seq_end: replay.end,
            lossy: replay.lossy,
            alt_screen: replay.alt_screen,
            private_modes: replay.private_modes,
            vt_tail: replay.vt_tail,
        };
        if !write_frame_bounded(writer, &replay_end).await {
            stop_read_tx.notify_one();
            return aborted;
        }

        let mut last_sent_meta = ctx.hello_meta;
        let mut exit_frontier: Option<u64> = None;
        let mut meta_tick = tokio::time::interval(PTY_META_POLL_INTERVAL);
        meta_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            // Priority 1: Handle urgent Close / Detach / ReaderClosed immediately
            // so sustained PTY output can never starve control replies.
            if let Ok(reply) = ctrl_rx.try_recv() {
                let exit = finish_ctrl(reply, writer, &write_state, &mut cursor).await;
                stop_read_tx.notify_one();
                return exit;
            }

            // Priority 2: Flush any pending ResizeAck / input backlog refusal frames.
            while let Ok(resize_res) = resize_res_rx.try_recv() {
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
                if !write_frame_bounded(writer, &frame).await {
                    stop_read_tx.notify_one();
                    return aborted;
                }
            }
            while let Ok(message) = input_err_rx.try_recv() {
                if !write_frame_bounded(
                    writer,
                    &SidecarFrame::Error {
                        code: ERR_INPUT_QUEUE_FULL,
                        message,
                    },
                )
                .await
                {
                    stop_read_tx.notify_one();
                    return aborted;
                }
            }

            // Register notification waiters BEFORE inspecting ring, metadata,
            // and exit state so a concurrent update cannot be missed and stall
            // until the next 250ms metadata poll.
            let ring_wait = write_ring_notify.notified();
            tokio::pin!(ring_wait);
            ring_wait.as_mut().enable();
            let meta_wait = write_meta_notify.notified();
            tokio::pin!(meta_wait);
            meta_wait.as_mut().enable();
            let exit_wait = write_exit_notify.notified();
            tokio::pin!(exit_wait);
            exit_wait.as_mut().enable();
            let eof_wait = write_eof_notify.notified();
            tokio::pin!(eof_wait);
            eof_wait.as_mut().enable();

            // Priority 3: Forward metadata changes comparing against the last
            // value delivered to THIS controller (seeded from Hello so a fg
            // change during attachment is never missed).
            let current_meta = {
                let g = write_state.lock().expect("shim state poisoned");
                (g.fg_pgrp, g.echo)
            };
            if current_meta != last_sent_meta {
                last_sent_meta = current_meta;
                if !write_frame_bounded(
                    writer,
                    &SidecarFrame::PtyMeta {
                        fg_pgrp: current_meta.0,
                        echo: current_meta.1,
                    },
                )
                .await
                {
                    stop_read_tx.notify_one();
                    return aborted;
                }
            }

            // Priority 4: Freeze a bounded final output frontier on natural
            // child exit once reader EOF arrives or FINAL_EOF_DRAIN_WAIT
            // elapses, so a background descendant continuously writing through
            // a retained slave fd cannot delay Exit indefinitely.
            let (maybe_exit, eof_deadline) = {
                let guard = write_state.lock().expect("shim state poisoned");
                if let Some(exit) = guard.exited.clone() {
                    let deadline = guard
                        .exited_at
                        .map(|t| t + FINAL_EOF_DRAIN_WAIT)
                        .unwrap_or_else(Instant::now);
                    if exit_frontier.is_none() && (guard.reader_eof || Instant::now() >= deadline) {
                        exit_frontier = Some(guard.tail_seq);
                    }
                    if let Some(frontier) = exit_frontier {
                        if cursor >= frontier {
                            (Some(exit), None)
                        } else {
                            (None, None)
                        }
                    } else {
                        (None, Some(deadline))
                    }
                } else {
                    (None, None)
                }
            };
            if let Some(exit) = maybe_exit {
                let ok = write_frame_bounded(writer, &SidecarFrame::Exit(exit)).await;
                stop_read_tx.notify_one();
                return AttachExit {
                    outcome: if ok {
                        AttachOutcome::CleanTerminalFrame
                    } else {
                        AttachOutcome::AbortedOrSuperseded
                    },
                    trigger_shutdown: true,
                };
            }

            // Priority 5: Emit at most ONE live output chunk per loop turn so
            // control frames and natural-exit bounds stay interleaved with
            // sustained output bursts.
            let next_read = write_state
                .lock()
                .expect("shim state poisoned")
                .read_from(cursor);
            match next_read {
                LiveRead::Chunk { start, mut bytes } => {
                    if let Some(frontier) = exit_frontier {
                        let allowed = frontier.saturating_sub(start) as usize;
                        if allowed == 0 {
                            cursor = frontier;
                            continue;
                        }
                        if bytes.len() > allowed {
                            bytes.truncate(allowed);
                        }
                    }
                    let len = bytes.len() as u64;
                    let frame = SidecarFrame::Output {
                        pty_seq_start: start,
                        bytes,
                    };
                    if !write_frame_bounded(writer, &frame).await {
                        stop_read_tx.notify_one();
                        return aborted;
                    }
                    cursor = start.saturating_add(len);
                    tokio::task::yield_now().await;
                    continue;
                }
                LiveRead::Lapped {
                    new_cursor,
                    alt_screen,
                    private_modes,
                    vt_tail,
                } => {
                    cursor = new_cursor;
                    if let Some(frontier) = exit_frontier {
                        if cursor >= frontier {
                            cursor = frontier;
                        }
                    }
                    let err_frame = SidecarFrame::Error {
                        code: ERR_LAPPED,
                        message: serde_json::json!({
                            "pty_seq_end": new_cursor,
                            "alt_screen": alt_screen,
                            "private_modes": private_modes,
                            "vt_tail": vt_tail,
                        })
                        .to_string(),
                    };
                    if !write_frame_bounded(writer, &err_frame).await {
                        stop_read_tx.notify_one();
                        return aborted;
                    }
                    continue;
                }
                LiveRead::CaughtUp => {}
            }

            let eof_timer = async {
                match eof_deadline {
                    Some(dl) => {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(dl)).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                biased;
                maybe_reply = ctrl_rx.recv() => {
                    let Some(reply) = maybe_reply else {
                        stop_read_tx.notify_one();
                        return aborted;
                    };
                    let exit = finish_ctrl(reply, writer, &write_state, &mut cursor).await;
                    stop_read_tx.notify_one();
                    return exit;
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
                    if !write_frame_bounded(writer, &frame).await {
                        stop_read_tx.notify_one();
                        return aborted;
                    }
                }
                Some(message) = input_err_rx.recv() => {
                    if !write_frame_bounded(
                        writer,
                        &SidecarFrame::Error {
                            code: ERR_INPUT_QUEUE_FULL,
                            message,
                        },
                    )
                    .await
                    {
                        stop_read_tx.notify_one();
                        return aborted;
                    }
                }
                _ = ring_wait => {}
                _ = exit_wait => {}
                _ = eof_wait => {}
                _ = eof_timer => {}
                _ = meta_wait => {}
                _ = meta_tick.tick() => {
                    #[cfg(unix)]
                    if let Some(fd) = write_master_fd.as_deref() {
                        use std::os::fd::AsFd;
                        let fg = chan_library::terminal_sessions::pty_foreground_pgrp(fd.as_fd());
                        let echo = Some(chan_library::terminal_sessions::pty_echoes_query(fd.as_fd()));
                        let mut g = write_state.lock().expect("shim state poisoned");
                        g.fg_pgrp = fg;
                        g.echo = echo;
                    }
                }
            }
        }
    };

    let exit = tokio::select! {
        biased;
        _ = &mut ctx.cancel_rx => AttachExit {
            outcome: AttachOutcome::AbortedOrSuperseded,
            trigger_shutdown: false,
        },
        (_, exit) = async {
            tokio::join!(read_fut, write_fut)
        } => exit,
    };
    (exit, ctx.cancel_rx)
}

// ---------------------------------------------------------------------------
// Devserver & CLI sidecar client helpers
// ---------------------------------------------------------------------------

/// Spawn a detached `chan __pty-shim` process, send `SpawnSpec` over stdin, and
/// wait for `ShimReady` on stdout.
pub fn spawn_shim_process(exe: &Path, spec: &SpawnSpec) -> Result<ShimReady> {
    const EXTRA_SCRUB: &[&str] = &[
        "CHAN_AGENT",
        "CHAN_DESKTOP_HANDOFF",
        "ARGV0",
        "CHAN_TUNNEL_TOKEN",
        "CHAN_DEVSERVER_TOKEN",
        "CHAN_TUNNEL_URL",
    ];

    #[cfg(windows)]
    {
        struct KillWindowsChildOnDrop(Option<chan_workspace::daemon_lock::DetachedPipedChild>);
        impl Drop for KillWindowsChildOnDrop {
            fn drop(&mut self) {
                if let Some(mut child) = self.0.take() {
                    child.kill_and_wait();
                }
            }
        }

        let mut env_remove: Vec<&str> =
            Vec::with_capacity(CHAN_SPAWN_ENV_KEYS.len() + EXTRA_SCRUB.len());
        env_remove.extend_from_slice(&CHAN_SPAWN_ENV_KEYS);
        env_remove.extend_from_slice(EXTRA_SCRUB);
        let child = chan_workspace::daemon_lock::spawn_detached_piped_stdio_only(
            exe,
            &[std::ffi::OsStr::new(PTY_SHIM_SUBCOMMAND)],
            &neutral_shim_cwd(),
            &env_remove,
        )
        .with_context(|| format!("spawning `{}` {PTY_SHIM_SUBCOMMAND}", exe.display()))?;
        let mut guard = KillWindowsChildOnDrop(Some(child));

        {
            let mut stdin = guard
                .0
                .as_mut()
                .and_then(|c| c.stdin.take())
                .context("taking __pty-shim stdin pipe")?;
            write_bootstrap_json(&mut stdin, spec)
                .context("writing SpawnSpec to __pty-shim stdin")?;
        }

        let mut stdout = guard
            .0
            .as_mut()
            .and_then(|c| c.stdout.take())
            .context("taking __pty-shim stdout pipe")?;
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<io::Result<ShimReady>>(1);
        std::thread::Builder::new()
            .name("pty-shim-ready".into())
            .spawn(move || {
                let res = read_bootstrap_json(&mut stdout);
                let _ = ready_tx.send(res);
            })
            .context("spawning __pty-shim readiness reader thread")?;

        let ready = match ready_rx.recv_timeout(SHIM_READY_TIMEOUT) {
            Ok(Ok(ready)) => ready,
            Ok(Err(err)) => {
                return Err(err)
                    .context("reading ShimReady acknowledgement from __pty-shim stdout");
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                bail!(
                    "timed out after {}s waiting for __pty-shim readiness acknowledgement",
                    SHIM_READY_TIMEOUT.as_secs()
                );
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                bail!("__pty-shim readiness reader terminated unexpectedly");
            }
        };
        match ready {
            ShimReady::Ok { .. } => {
                let _ = guard.0.take();
                Ok(ready)
            }
            ShimReady::Err { message } => {
                if let Some(mut child) = guard.0.take() {
                    child.wait();
                }
                bail!("__pty-shim startup failed: {message}");
            }
        }
    }

    #[cfg(not(windows))]
    {
        struct KillChildOnDrop(Option<std::process::Child>);
        impl Drop for KillChildOnDrop {
            fn drop(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        let mut cmd = Command::new(exe);
        cmd.arg(PTY_SHIM_SUBCOMMAND)
            .current_dir(neutral_shim_cwd())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Scrub inherited ARGV0 / CHAN_* session variables so parent terminal
        // state never alters `__pty-shim` dispatch.
        for key in CHAN_SPAWN_ENV_KEYS.iter().chain(EXTRA_SCRUB.iter()) {
            cmd.env_remove(key);
        }

        let child = chan_workspace::daemon_lock::spawn_without_inheriting_stdio(&mut cmd)
            .with_context(|| format!("spawning `{}` {PTY_SHIM_SUBCOMMAND}", exe.display()))?;
        let mut guard = KillChildOnDrop(Some(child));

        {
            let mut stdin = guard
                .0
                .as_mut()
                .and_then(|c| c.stdin.take())
                .context("taking __pty-shim stdin pipe")?;
            write_bootstrap_json(&mut stdin, spec)
                .context("writing SpawnSpec to __pty-shim stdin")?;
        }

        let mut stdout = guard
            .0
            .as_mut()
            .and_then(|c| c.stdout.take())
            .context("taking __pty-shim stdout pipe")?;
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<io::Result<ShimReady>>(1);
        std::thread::Builder::new()
            .name("pty-shim-ready".into())
            .spawn(move || {
                let res = read_bootstrap_json(&mut stdout);
                let _ = ready_tx.send(res);
            })
            .context("spawning __pty-shim readiness reader thread")?;

        let ready = match ready_rx.recv_timeout(SHIM_READY_TIMEOUT) {
            Ok(Ok(ready)) => ready,
            Ok(Err(err)) => {
                return Err(err)
                    .context("reading ShimReady acknowledgement from __pty-shim stdout");
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                bail!(
                    "timed out after {}s waiting for __pty-shim readiness acknowledgement",
                    SHIM_READY_TIMEOUT.as_secs()
                );
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                bail!("__pty-shim readiness reader terminated unexpectedly");
            }
        };
        // Reap direct Unix shim children asynchronously on a single background
        // reaper thread so closed shims never accumulate as zombies while the
        // devserver stays alive (leaving live shims untouched across warm restarts
        // when the parent exits and init/subreaper inherits them).
        match ready {
            ShimReady::Ok { .. } => {
                if let Some(child) = guard.0.take() {
                    #[cfg(unix)]
                    reap_detached_shim_child(child);
                    #[cfg(not(unix))]
                    let _ = child;
                }
                Ok(ready)
            }
            ShimReady::Err { message } => {
                if let Some(mut child) = guard.0.take() {
                    let _ = child.wait();
                }
                bail!("__pty-shim startup failed: {message}");
            }
        }
    }
}

#[cfg(unix)]
fn reap_detached_shim_child(child: std::process::Child) {
    use std::sync::OnceLock;
    static REAP_TX: OnceLock<std::sync::mpsc::Sender<std::process::Child>> = OnceLock::new();
    let tx = REAP_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<std::process::Child>();
        let _ = std::thread::Builder::new()
            .name("pty-shim-reaper".into())
            .spawn(move || {
                let mut children: Vec<std::process::Child> = Vec::new();
                loop {
                    if children.is_empty() {
                        match rx.recv() {
                            Ok(child) => children.push(child),
                            Err(_) => break,
                        }
                    } else {
                        while let Ok(child) = rx.try_recv() {
                            children.push(child);
                        }
                    }
                    children.retain_mut(|c| match c.try_wait() {
                        Ok(Some(_)) | Err(_) => false,
                        Ok(None) => true,
                    });
                    if !children.is_empty() {
                        match rx.recv_timeout(Duration::from_millis(25)) {
                            Ok(child) => children.push(child),
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                }
            });
        tx
    });
    let _ = tx.send(child);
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
        let path = Path::new(endpoint);
        chan_shell::validate_control_socket_node(path)
            .with_context(|| format!("validating sidecar socket {endpoint}"))?;
        let my_uid = rustix::process::geteuid().as_raw();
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

/// Probe result distinguishing a full compatible `Hello` from a version-skewed
/// live shim whose frozen `HelloPrefix` still identifies its owner.
pub enum HelloProbe {
    Compatible(HelloFrame),
    VersionSkew(HelloPrefix),
}

/// Probe an endpoint's authenticated `Hello` frame (used by startup discovery
/// and orphan inspection), decoding the frozen `HelloPrefix` first so future or
/// mismatched protocol versions are recognized as live rather than stale.
pub async fn probe_endpoint_hello(endpoint: &str) -> Result<HelloProbe> {
    let mut stream = connect_verified_client(endpoint).await?;
    let (tag, payload) =
        tokio::time::timeout(CLIENT_HANDSHAKE_TIMEOUT, read_client_raw(&mut stream))
            .await
            .with_context(|| format!("timed out reading Hello from {endpoint}"))?
            .with_context(|| format!("reading Hello from {endpoint}"))?;
    if tag != TAG_HELLO {
        bail!("expected Hello (0x01) from {endpoint}, got 0x{tag:02x}");
    }
    let (prefix, _) = decode_hello_prefix(&payload)
        .with_context(|| format!("decoding frozen Hello prefix from {endpoint}"))?;
    if prefix.version != SIDECAR_PROTOCOL_VERSION {
        return Ok(HelloProbe::VersionSkew(prefix));
    }
    match decode_frame(tag, &payload) {
        Ok(SidecarFrame::Hello(hello)) => Ok(HelloProbe::Compatible(*hello)),
        Err(_) => Ok(HelloProbe::VersionSkew(prefix)),
        Ok(_) => unreachable!(),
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
/// bridge pumping `SidecarCommand` / `SidecarControl` / `SidecarEvent`.
///
/// Safe to call from any thread -- including a Tokio `multi_thread` worker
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
            let hello = *hello;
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

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<SidecarCommand>(128);
        let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::unbounded_channel::<SidecarControl>();
        let (event_tx, event_rx) =
            tokio::sync::mpsc::channel::<SidecarEvent>(CLIENT_EVENT_QUEUE_CAP);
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
            ctrl_tx,
            event_rx,
            retired: retired.clone(),
        };
        if init_tx.send(Ok((conn, hello))).is_err() {
            return;
        }

        match stream {
            #[cfg(unix)]
            ClientStream::Unix(s) => {
                let (r, w) = tokio::io::split(s);
                pump_client_stream(r, w, cmd_rx, ctrl_rx, event_tx, retired).await;
            }
            #[cfg(windows)]
            ClientStream::Windows(s) => {
                let (r, w) = tokio::io::split(s);
                pump_client_stream(r, w, cmd_rx, ctrl_rx, event_tx, retired).await;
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
    mut ctrl_rx: tokio::sync::mpsc::UnboundedReceiver<SidecarControl>,
    event_tx: tokio::sync::mpsc::Sender<SidecarEvent>,
    retired: Arc<AtomicBool>,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    /// Maximum time the client pump blocks waiting for downstream `event_rx`
    /// capacity on a live `Output` frame before absorbing overflow into a
    /// client-side `VtModeTracker` and coalescing into a `SidecarEvent::Lapped`
    /// recovery. Staying well below `IPC_WRITE_TIMEOUT` (5s) guarantees a slow
    /// view never causes transport timeout teardown of a healthy shell.
    const CLIENT_OUTPUT_PACE_BUDGET: Duration = Duration::from_millis(200);

    let pending_detach: Arc<Mutex<Option<std::sync::mpsc::SyncSender<bool>>>> =
        Arc::new(Mutex::new(None));
    let pending_close: Arc<Mutex<Option<std::sync::mpsc::SyncSender<Option<ShimExit>>>>> =
        Arc::new(Mutex::new(None));
    // Incremented whenever the shim returns ERR_INPUT_QUEUE_FULL so an in-flight
    // chunked paste or oversized InputSequence aborts remaining parts/Enter.
    let input_reject_gen = Arc::new(AtomicU64::new(0));
    // Latched stop flag so a stop fired while the sibling future is mid-write
    // can never be missed and strand `tokio::join!`.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);

    let read_detach = pending_detach.clone();
    let read_close = pending_close.clone();
    let read_reject_gen = input_reject_gen.clone();
    let read_stop_tx = stop_tx.clone();
    let mut read_stop_rx = stop_rx.clone();
    let read_event_tx = event_tx.clone();
    let read_fut = async move {
        let mut frame_reader = FrameReader::new();
        let mut vt_tracker = VtModeTracker::new();
        let mut pending_lap: Option<u64> = None;
        let mut pending_meta: Option<(Option<u32>, Option<bool>)> = None;

        async fn flush_pending_lap(
            pending_lap: &mut Option<u64>,
            vt_tracker: &VtModeTracker,
            event_tx: &tokio::sync::mpsc::Sender<SidecarEvent>,
            stop_rx: &mut tokio::sync::watch::Receiver<bool>,
            blocking: bool,
        ) -> bool {
            let Some(pty_seq_end) = *pending_lap else {
                return true;
            };
            let ev = SidecarEvent::Lapped {
                pty_seq_end,
                alt_screen: vt_tracker.alt_screen(),
                private_modes: vt_tracker.private_modes(),
                vt_tail: vt_tracker.pending_bytes(),
            };
            if blocking {
                let ok = tokio::select! {
                    biased;
                    _ = stop_rx.wait_for(|v| *v) => false,
                    res = event_tx.send(ev) => res.is_ok(),
                };
                if ok {
                    *pending_lap = None;
                }
                ok
            } else {
                match event_tx.try_send(ev) {
                    Ok(()) => {
                        *pending_lap = None;
                        true
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => true,
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => false,
                }
            }
        }

        async fn flush_pending_meta(
            pending_meta: &mut Option<(Option<u32>, Option<bool>)>,
            event_tx: &tokio::sync::mpsc::Sender<SidecarEvent>,
            stop_rx: &mut tokio::sync::watch::Receiver<bool>,
            blocking: bool,
        ) -> bool {
            let Some((fg_pgrp, echo)) = *pending_meta else {
                return true;
            };
            let ev = SidecarEvent::PtyMeta { fg_pgrp, echo };
            if blocking {
                let ok = tokio::select! {
                    biased;
                    _ = stop_rx.wait_for(|v| *v) => false,
                    res = event_tx.send(ev) => res.is_ok(),
                };
                if ok {
                    *pending_meta = None;
                }
                ok
            } else {
                match event_tx.try_send(ev) {
                    Ok(()) => {
                        *pending_meta = None;
                        true
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => true,
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => false,
                }
            }
        }

        loop {
            if *read_stop_rx.borrow() {
                break;
            }
            let has_pending = pending_lap.is_some() || pending_meta.is_some();
            let frame = tokio::select! {
                biased;
                _ = read_stop_rx.wait_for(|v| *v) => break,
                permit = read_event_tx.reserve(), if has_pending => {
                    match permit {
                        Ok(permit) => {
                            if let Some(pty_seq_end) = pending_lap.take() {
                                permit.send(SidecarEvent::Lapped {
                                    pty_seq_end,
                                    alt_screen: vt_tracker.alt_screen(),
                                    private_modes: vt_tracker.private_modes(),
                                    vt_tail: vt_tracker.pending_bytes(),
                                });
                            } else if let Some((fg_pgrp, echo)) = pending_meta.take() {
                                permit.send(SidecarEvent::PtyMeta { fg_pgrp, echo });
                            }
                            continue;
                        }
                        Err(_) => {
                            let _ = read_stop_tx.send(true);
                            break;
                        }
                    }
                }
                res = frame_reader.read_frame(&mut reader) => res,
            };
            match frame {
                Ok(SidecarFrame::Replay {
                    pty_seq_start,
                    bytes,
                }) => {
                    vt_tracker.feed(&bytes);
                    let ok = tokio::select! {
                        biased;
                        _ = read_stop_rx.wait_for(|v| *v) => false,
                        res = read_event_tx.send(SidecarEvent::ReplayChunk {
                            pty_seq_start,
                            bytes,
                        }) => res.is_ok(),
                    };
                    if !ok {
                        let _ = read_stop_tx.send(true);
                        break;
                    }
                }
                Ok(SidecarFrame::ReplayEnd {
                    pty_seq_end,
                    lossy,
                    alt_screen,
                    private_modes,
                    vt_tail,
                }) => {
                    vt_tracker.reset_to(alt_screen, &private_modes, &vt_tail);
                    pending_lap = None;
                    let ok = tokio::select! {
                        biased;
                        _ = read_stop_rx.wait_for(|v| *v) => false,
                        res = read_event_tx.send(SidecarEvent::ReplayEnd {
                            pty_seq_end,
                            lossy,
                            alt_screen,
                            private_modes,
                            vt_tail,
                        }) => res.is_ok(),
                    };
                    if !ok {
                        let _ = read_stop_tx.send(true);
                        break;
                    }
                }
                Ok(SidecarFrame::Output {
                    pty_seq_start,
                    bytes,
                }) => {
                    let end_seq = pty_seq_start.saturating_add(bytes.len() as u64);
                    vt_tracker.feed(&bytes);
                    if pending_lap.is_some() {
                        pending_lap = Some(end_seq);
                        if !flush_pending_lap(
                            &mut pending_lap,
                            &vt_tracker,
                            &read_event_tx,
                            &mut read_stop_rx,
                            false,
                        )
                        .await
                        {
                            let _ = read_stop_tx.send(true);
                            break;
                        }
                        continue;
                    }
                    if pending_meta.is_some()
                        && !flush_pending_meta(
                            &mut pending_meta,
                            &read_event_tx,
                            &mut read_stop_rx,
                            false,
                        )
                        .await
                    {
                        let _ = read_stop_tx.send(true);
                        break;
                    }
                    let ev = SidecarEvent::Output {
                        pty_seq_start,
                        bytes,
                    };
                    match tokio::select! {
                        biased;
                        _ = read_stop_rx.wait_for(|v| *v) => Err(None),
                        res = tokio::time::timeout(CLIENT_OUTPUT_PACE_BUDGET, read_event_tx.send(ev)) => match res {
                            Ok(Ok(())) => Ok(()),
                            Ok(Err(_)) => Err(None),
                            Err(_) => Err(Some(())),
                        },
                    } {
                        Ok(()) => {}
                        Err(Some(())) => {
                            // Slow downstream consumer: absorb into client-side
                            // VtModeTracker and coalesce into a Lapped event
                            // instead of stalling socket reads past shim timeout.
                            pending_lap = Some(end_seq);
                        }
                        Err(None) => {
                            let _ = read_stop_tx.send(true);
                            break;
                        }
                    }
                }
                Ok(SidecarFrame::PtyMeta { fg_pgrp, echo }) => {
                    pending_meta = Some((fg_pgrp, echo));
                    if !flush_pending_lap(
                        &mut pending_lap,
                        &vt_tracker,
                        &read_event_tx,
                        &mut read_stop_rx,
                        false,
                    )
                    .await
                    {
                        let _ = read_stop_tx.send(true);
                        break;
                    }
                    if pending_lap.is_none()
                        && !flush_pending_meta(
                            &mut pending_meta,
                            &read_event_tx,
                            &mut read_stop_rx,
                            false,
                        )
                        .await
                    {
                        let _ = read_stop_tx.send(true);
                        break;
                    }
                }
                Ok(SidecarFrame::ResizeAck {
                    rows,
                    cols,
                    px_w,
                    px_h,
                }) => {
                    let ok = tokio::select! {
                        biased;
                        _ = read_stop_rx.wait_for(|v| *v) => false,
                        res = read_event_tx.send(SidecarEvent::ResizeApplied(PtySize {
                            rows,
                            cols,
                            pixel_width: px_w,
                            pixel_height: px_h,
                        })) => res.is_ok(),
                    };
                    if !ok {
                        let _ = read_stop_tx.send(true);
                        break;
                    }
                }
                Ok(SidecarFrame::DetachAck) => {
                    let _ = flush_pending_lap(
                        &mut pending_lap,
                        &vt_tracker,
                        &read_event_tx,
                        &mut read_stop_rx,
                        true,
                    )
                    .await;
                    let _ = flush_pending_meta(
                        &mut pending_meta,
                        &read_event_tx,
                        &mut read_stop_rx,
                        true,
                    )
                    .await;
                    if let Some(ack) = read_detach.lock().expect("detach lock poisoned").take() {
                        let _ = ack.send(true);
                    }
                    let _ = read_stop_tx.send(true);
                    break;
                }
                Ok(SidecarFrame::Exit(exit)) => {
                    retired.store(true, Ordering::Release);
                    let _ = flush_pending_lap(
                        &mut pending_lap,
                        &vt_tracker,
                        &read_event_tx,
                        &mut read_stop_rx,
                        true,
                    )
                    .await;
                    let _ = flush_pending_meta(
                        &mut pending_meta,
                        &read_event_tx,
                        &mut read_stop_rx,
                        true,
                    )
                    .await;
                    if let Some(done) = read_close.lock().expect("close lock poisoned").take() {
                        let _ = done.send(Some(exit.clone()));
                    }
                    // Reliable terminal delivery: wait for consumer to drain
                    // any queued output rather than discarding Exit on a full
                    // channel.
                    let _ = read_event_tx.send(SidecarEvent::Exit(exit)).await;
                    let _ = read_stop_tx.send(true);
                    break;
                }
                Ok(SidecarFrame::Error { code, message }) => {
                    if code == ERR_LAPPED {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&message) {
                            let pty_seq_end = v["pty_seq_end"].as_u64().unwrap_or(0);
                            let alt_screen = v["alt_screen"].as_bool().unwrap_or(false);
                            let private_modes: Vec<u16> = v["private_modes"]
                                .as_array()
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|n| {
                                            n.as_u64().and_then(|v| u16::try_from(v).ok())
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            let vt_tail: Vec<u8> = v["vt_tail"]
                                .as_array()
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|n| {
                                            n.as_u64().and_then(|v| u8::try_from(v).ok())
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            vt_tracker.reset_to(alt_screen, &private_modes, &vt_tail);
                            pending_lap = None;
                            let ok = tokio::select! {
                                biased;
                                _ = read_stop_rx.wait_for(|v| *v) => false,
                                res = read_event_tx.send(SidecarEvent::Lapped {
                                    pty_seq_end,
                                    alt_screen,
                                    private_modes,
                                    vt_tail,
                                }) => res.is_ok(),
                            };
                            if !ok {
                                let _ = read_stop_tx.send(true);
                                break;
                            }
                        }
                    } else if code == ERR_RESIZE_FAILED {
                        let _ = read_event_tx.send(SidecarEvent::ResizeError(message)).await;
                    } else if code == ERR_INPUT_QUEUE_FULL {
                        read_reject_gen.fetch_add(1, Ordering::Release);
                        let _ = read_event_tx
                            .send(SidecarEvent::InputRejected(message))
                            .await;
                    } else {
                        if let Some(ack) = read_detach.lock().expect("detach lock poisoned").take()
                        {
                            let _ = ack.send(false);
                        }
                        if let Some(done) = read_close.lock().expect("close lock poisoned").take() {
                            let _ = done.send(None);
                        }
                        let _ = read_event_tx
                            .send(SidecarEvent::Disconnected(format!(
                                "shim error {code}: {message}"
                            )))
                            .await;
                        let _ = read_stop_tx.send(true);
                        break;
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    if let Some(ack) = read_detach.lock().expect("detach lock poisoned").take() {
                        let _ = ack.send(false);
                    }
                    if let Some(done) = read_close.lock().expect("close lock poisoned").take() {
                        let _ = done.send(None);
                    }
                    let _ = read_event_tx
                        .send(SidecarEvent::Disconnected(err.to_string()))
                        .await;
                    let _ = read_stop_tx.send(true);
                    break;
                }
            }
        }
    };

    let write_detach = pending_detach.clone();
    let write_close = pending_close.clone();
    let write_reject_gen = input_reject_gen;
    let write_stop_tx = stop_tx.clone();
    let mut write_stop_rx = stop_rx;
    let write_fut = async move {
        enum WriteStep {
            Frame(SidecarFrame),
            Gap(Duration),
        }

        async fn wait_stop_flag(rx: &mut tokio::sync::watch::Receiver<bool>) {
            let _ = rx.wait_for(|v| *v).await;
        }

        let mut cmd_closed = false;
        let mut ctrl_closed = false;
        loop {
            if *write_stop_rx.borrow() || (cmd_closed && ctrl_closed) {
                let _ = write_stop_tx.send(true);
                break;
            }
            // Priority biased select: Close / Detach / UpdateMeta always jump
            // ahead of queued data-plane Input frames.
            let (steps, track_rejection): (Vec<WriteStep>, bool) = tokio::select! {
                biased;
                _ = wait_stop_flag(&mut write_stop_rx) => break,
                maybe_ctrl = ctrl_rx.recv(), if !ctrl_closed => {
                    let Some(ctrl) = maybe_ctrl else {
                        ctrl_closed = true;
                        continue;
                    };
                    (
                        vec![WriteStep::Frame(match ctrl {
                            SidecarControl::UpdateMeta(meta_json) => {
                                SidecarFrame::UpdateMeta(meta_json)
                            }
                            SidecarControl::Detach(ack) => {
                                *write_detach.lock().expect("detach lock poisoned") = Some(ack);
                                SidecarFrame::Detach
                            }
                            SidecarControl::Close { grace_ms, done } => {
                                *write_close.lock().expect("close lock poisoned") = Some(done);
                                SidecarFrame::Close { grace_ms }
                            }
                        })],
                        false,
                    )
                }
                maybe_cmd = cmd_rx.recv(), if !cmd_closed => {
                    let Some(cmd) = maybe_cmd else {
                        cmd_closed = true;
                        continue;
                    };
                    match cmd {
                        // Chunk raw pastes into bounded <= 64 KiB wire frames
                        // in order so ordinary large (>1 MiB) pastes never hit
                        // the 1 MiB frame ceiling or tear down a healthy shell.
                        SidecarCommand::Input(data) => {
                            if data.is_empty() {
                                continue;
                            }
                            let chunks: Vec<WriteStep> = data
                                .chunks(MAX_DATA_CHUNK_BYTES)
                                .map(|chunk| WriteStep::Frame(SidecarFrame::Input(chunk.to_vec())))
                                .collect();
                            let multi = chunks.len() > 1;
                            (chunks, multi)
                        }
                        SidecarCommand::InputSequence { parts, gap } => {
                            let gap_ms = u32::try_from(gap.as_millis()).unwrap_or(u32::MAX);
                            let wire = SidecarFrame::InputSequence {
                                gap_ms,
                                parts: parts.clone(),
                            };
                            if encode_frame(&wire).is_ok() {
                                (vec![WriteStep::Frame(wire)], false)
                            } else {
                                // Oversized multi-part sequence (for example
                                // a >1 MiB paste + Enter): stream bounded
                                // chunks with inter-part gaps and abort the
                                // remainder (including trailing Enter) if the
                                // shim rejects any earlier chunk.
                                let clamped_gap = gap.min(Duration::from_secs(10));
                                let mut steps = Vec::new();
                                for (idx, part) in parts.into_iter().enumerate() {
                                    if idx > 0 && !clamped_gap.is_zero() {
                                        steps.push(WriteStep::Gap(clamped_gap));
                                    }
                                    for chunk in part.chunks(MAX_DATA_CHUNK_BYTES) {
                                        steps.push(WriteStep::Frame(SidecarFrame::Input(
                                            chunk.to_vec(),
                                        )));
                                    }
                                }
                                if steps.is_empty() {
                                    continue;
                                }
                                (steps, true)
                            }
                        }
                        SidecarCommand::ProgramStatusReply(bytes) => {
                            (vec![WriteStep::Frame(SidecarFrame::ProgramStatusReply(bytes))], false)
                        }
                        SidecarCommand::Resize(size) => (
                            vec![WriteStep::Frame(SidecarFrame::Resize {
                                rows: size.rows,
                                cols: size.cols,
                                px_w: size.pixel_width,
                                px_h: size.pixel_height,
                            })],
                            false,
                        ),
                        SidecarCommand::Redraw => {
                            (vec![WriteStep::Frame(SidecarFrame::Redraw)], false)
                        }
                    }
                }
            };
            let start_reject_gen = write_reject_gen.load(Ordering::Acquire);
            let mut failed_transport = false;
            let mut abort_sequence = false;
            for step in &steps {
                if *write_stop_rx.borrow() {
                    failed_transport = true;
                    break;
                }
                if track_rejection && write_reject_gen.load(Ordering::Acquire) != start_reject_gen {
                    break;
                }
                match step {
                    WriteStep::Gap(delay) => {
                        let sleep = tokio::time::sleep(*delay);
                        tokio::pin!(sleep);
                        loop {
                            tokio::select! {
                                biased;
                                _ = wait_stop_flag(&mut write_stop_rx) => {
                                    failed_transport = true;
                                    break;
                                }
                                maybe_ctrl = ctrl_rx.recv(), if !ctrl_closed => {
                                    if let Some(ctrl) = maybe_ctrl {
                                        let stop_sequence =
                                            !matches!(ctrl, SidecarControl::UpdateMeta(_));
                                        let ctrl_frame = match ctrl {
                                            SidecarControl::UpdateMeta(meta_json) => {
                                                SidecarFrame::UpdateMeta(meta_json)
                                            }
                                            SidecarControl::Detach(ack) => {
                                                *write_detach
                                                    .lock()
                                                    .expect("detach lock poisoned") = Some(ack);
                                                SidecarFrame::Detach
                                            }
                                            SidecarControl::Close { grace_ms, done } => {
                                                *write_close
                                                    .lock()
                                                    .expect("close lock poisoned") = Some(done);
                                                SidecarFrame::Close { grace_ms }
                                            }
                                        };
                                        match write_frame_checked(&mut writer, &ctrl_frame).await {
                                            FrameWriteOutcome::Sent => {
                                                if stop_sequence {
                                                    abort_sequence = true;
                                                    break;
                                                }
                                            }
                                            FrameWriteOutcome::InvalidFrame(msg) => {
                                                let _ = event_tx
                                                    .send(SidecarEvent::InputRejected(msg))
                                                    .await;
                                                if stop_sequence {
                                                    abort_sequence = true;
                                                    break;
                                                }
                                            }
                                            FrameWriteOutcome::TransportFailed => {
                                                if let Some(ack) = write_detach
                                                    .lock()
                                                    .expect("detach lock poisoned")
                                                    .take()
                                                {
                                                    let _ = ack.send(false);
                                                }
                                                if let Some(done) = write_close
                                                    .lock()
                                                    .expect("close lock poisoned")
                                                    .take()
                                                {
                                                    let _ = done.send(None);
                                                }
                                                let _ = event_tx
                                                    .send(SidecarEvent::Disconnected(
                                                        "write failed".into(),
                                                    ))
                                                    .await;
                                                let _ = write_stop_tx.send(true);
                                                failed_transport = true;
                                                break;
                                            }
                                        }
                                    } else {
                                        ctrl_closed = true;
                                    }
                                }
                                _ = &mut sleep => break,
                            }
                        }
                        if failed_transport || abort_sequence {
                            break;
                        }
                    }
                    WriteStep::Frame(frame) => {
                        match write_frame_checked(&mut writer, frame).await {
                            FrameWriteOutcome::Sent => {}
                            FrameWriteOutcome::InvalidFrame(msg) => {
                                let _ = event_tx.send(SidecarEvent::InputRejected(msg)).await;
                                break;
                            }
                            FrameWriteOutcome::TransportFailed => {
                                if let Some(ack) =
                                    write_detach.lock().expect("detach lock poisoned").take()
                                {
                                    let _ = ack.send(false);
                                }
                                if let Some(done) =
                                    write_close.lock().expect("close lock poisoned").take()
                                {
                                    let _ = done.send(None);
                                }
                                let _ = event_tx
                                    .send(SidecarEvent::Disconnected("write failed".into()))
                                    .await;
                                let _ = write_stop_tx.send(true);
                                failed_transport = true;
                                break;
                            }
                        }
                    }
                }
            }
            if failed_transport {
                break;
            }
        }
    };

    tokio::join!(read_fut, write_fut);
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
                ..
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

    #[tokio::test]
    async fn bidirectional_flood_output_and_rapid_input_never_corrupts_frames() {
        let spec = test_spec(2 * 1024 * 1024);
        let state = Arc::new(Mutex::new(ShimRingState::new(&spec)));
        let ring_notify = Arc::new(Notify::new());
        let meta_notify = Arc::new(Notify::new());
        let exit_notify = Arc::new(Notify::new());
        let eof_notify = Arc::new(Notify::new());
        let (write_tx, mut write_rx, write_budget) = PtyWriteQueue::new();
        let (done_tx, _done_rx) = tokio::sync::mpsc::unbounded_channel();
        let (shutdown_tx, _shutdown_rx) = oneshot::channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();

        // Small duplex buffer forces partial reads/writes and heavy select!
        // contention in BOTH `run_attached_io` and `pump_client_stream`.
        let (server_io, client_io) = tokio::io::duplex(256);
        let (mut srv_r, mut srv_w) = tokio::io::split(server_io);
        let (cli_r, cli_w) = tokio::io::split(client_io);

        let ctx = ControllerTaskCtx {
            epoch: 1,
            active_epoch: Arc::new(AtomicU64::new(1)),
            replay: ReplaySnapshot {
                start: 0,
                end: 0,
                lossy: false,
                alt_screen: false,
                private_modes: vec![],
                vt_tail: vec![],
                bytes: vec![],
            },
            hello_meta: (None, None),
            state: state.clone(),
            ring_notify: ring_notify.clone(),
            meta_notify: meta_notify.clone(),
            exit_notify: exit_notify.clone(),
            eof_notify: eof_notify.clone(),
            write_tx,
            child_pid: None,
            child_creation_time: 0,
            child_killer: Arc::new(Mutex::new(None)),
            master_holder: Arc::new(Mutex::new(None)),
            #[cfg(unix)]
            master_fd: None,
            done_tx,
            shutdown_tx: Arc::new(Mutex::new(Some(shutdown_tx))),
            cancel_rx,
        };
        let srv_task = tokio::spawn(async move {
            run_attached_io(&mut srv_r, &mut srv_w, ctx).await;
        });

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(256);
        let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(64);
        let retired = Arc::new(AtomicBool::new(false));
        let cli_task = tokio::spawn(async move {
            pump_client_stream(cli_r, cli_w, cmd_rx, ctrl_rx, event_tx, retired).await;
        });

        // Drain client events concurrently so bounded backpressure flows cleanly.
        let event_consumer = tokio::spawn(async move {
            let mut got_replay_end = false;
            let mut total_out = 0usize;
            let mut last_fg = None;
            let mut disconnected_err = None;
            while let Some(ev) = event_rx.recv().await {
                match ev {
                    SidecarEvent::ReplayEnd { .. } => got_replay_end = true,
                    SidecarEvent::Output { bytes, .. } => total_out += bytes.len(),
                    SidecarEvent::PtyMeta { fg_pgrp, .. } => last_fg = fg_pgrp,
                    SidecarEvent::Disconnected(msg) => disconnected_err = Some(msg),
                    _ => {}
                }
            }
            (got_replay_end, total_out, last_fg, disconnected_err)
        });

        // Concurrent output flood from shim ring + metadata notifications.
        let total_output_chunks = 200usize;
        let chunk_payload = vec![b'Z'; 512];
        let expected_output_bytes = total_output_chunks * chunk_payload.len();
        let flood_state = state.clone();
        let flood_ring_notify = ring_notify.clone();
        let flood_meta_notify = meta_notify.clone();
        let flood_task = tokio::spawn(async move {
            for i in 0..total_output_chunks {
                {
                    let mut g = flood_state.lock().expect("state poisoned");
                    g.append(&chunk_payload);
                    if i % 10 == 0 {
                        g.fg_pgrp = Some(1000 + i as u32);
                    }
                }
                flood_ring_notify.notify_waiters();
                if i % 10 == 0 {
                    flood_meta_notify.notify_waiters();
                }
                tokio::task::yield_now().await;
            }
        });

        // Concurrent rapid input burst from client (300 frames).
        let total_inputs = 300usize;
        let input_task = tokio::spawn(async move {
            for i in 0..total_inputs {
                let payload = format!("in-{i:04}-payload-0123456789\n").into_bytes();
                cmd_tx
                    .send(SidecarCommand::Input(payload))
                    .await
                    .expect("send input");
            }
            cmd_tx
        });

        let mut received_inputs = Vec::with_capacity(total_inputs);
        let collect_inputs = tokio::spawn(async move {
            while received_inputs.len() < total_inputs {
                let (_epoch, bytes, job) = write_rx.recv().await.expect("write_rx open");
                write_budget.jobs.fetch_sub(1, Ordering::AcqRel);
                write_budget.bytes.fetch_sub(bytes, Ordering::AcqRel);
                if let PtyWriteJob::Input(data) = job {
                    received_inputs.push(data);
                }
            }
            received_inputs
        });

        flood_task.await.unwrap();
        let cmd_tx = input_task.await.unwrap();
        let received_inputs = tokio::time::timeout(Duration::from_secs(10), collect_inputs)
            .await
            .expect("timed out receiving all inputs")
            .unwrap();
        assert_eq!(received_inputs.len(), total_inputs);
        for (i, data) in received_inputs.iter().enumerate() {
            assert_eq!(
                data.as_slice(),
                format!("in-{i:04}-payload-0123456789\n").as_bytes()
            );
        }

        // Wait until all flooded bytes have been read by the consumer before detaching.
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while state.lock().expect("state").tail_seq < expected_output_bytes as u64
            && Instant::now() < wait_deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Clean detach via priority control lane confirms framing stayed 100% synchronized.
        let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
        ctrl_tx.send(SidecarControl::Detach(ack_tx)).unwrap();
        let acked = tokio::task::spawn_blocking(move || {
            ack_rx.recv_timeout(Duration::from_secs(5)).unwrap()
        })
        .await
        .unwrap();
        assert!(acked, "expected real DetachAck");
        drop(ctrl_tx);
        drop(cmd_tx);

        srv_task.await.unwrap();
        cli_task.await.unwrap();

        let (got_replay_end, total_out, last_fg, disconnected_err) = event_consumer.await.unwrap();
        assert!(
            disconnected_err.is_none(),
            "unexpected disconnect/frame error: {disconnected_err:?}"
        );
        assert!(got_replay_end);
        assert_eq!(total_out, expected_output_bytes);
        assert_eq!(last_fg, Some(1190));
    }

    #[tokio::test]
    async fn echoing_large_paste_and_detach_disconnect_never_deadlock_or_false_ack() {
        let spec = test_spec(2 * 1024 * 1024);
        let state = Arc::new(Mutex::new(ShimRingState::new(&spec)));
        let ring_notify = Arc::new(Notify::new());
        let meta_notify = Arc::new(Notify::new());
        let exit_notify = Arc::new(Notify::new());
        let eof_notify = Arc::new(Notify::new());
        let (write_tx, mut write_rx, write_budget) = PtyWriteQueue::new();
        let (done_tx, _done_rx) = tokio::sync::mpsc::unbounded_channel();
        let (shutdown_tx, _shutdown_rx) = oneshot::channel();
        let (cancel_tx, cancel_rx) = oneshot::channel();

        // Tight 512B duplex buffer + 24 KiB echoing paste would deadlock any
        // single-loop half-duplex IPC implementation.
        let (server_io, client_io) = tokio::io::duplex(512);
        let (mut srv_r, mut srv_w) = tokio::io::split(server_io);
        let (cli_r, cli_w) = tokio::io::split(client_io);

        let ctx = ControllerTaskCtx {
            epoch: 1,
            active_epoch: Arc::new(AtomicU64::new(1)),
            replay: ReplaySnapshot {
                start: 0,
                end: 0,
                lossy: false,
                alt_screen: false,
                private_modes: vec![],
                vt_tail: vec![],
                bytes: vec![],
            },
            hello_meta: (None, None),
            state: state.clone(),
            ring_notify: ring_notify.clone(),
            meta_notify: meta_notify.clone(),
            exit_notify: exit_notify.clone(),
            eof_notify: eof_notify.clone(),
            write_tx,
            child_pid: None,
            child_creation_time: 0,
            child_killer: Arc::new(Mutex::new(None)),
            master_holder: Arc::new(Mutex::new(None)),
            #[cfg(unix)]
            master_fd: None,
            done_tx,
            shutdown_tx: Arc::new(Mutex::new(Some(shutdown_tx))),
            cancel_rx,
        };
        let srv_task = tokio::spawn(async move {
            run_attached_io(&mut srv_r, &mut srv_w, ctx).await;
        });

        let echo_state = state.clone();
        let echo_notify = ring_notify.clone();
        let echo_task = tokio::spawn(async move {
            while let Some((_epoch, bytes, job)) = write_rx.recv().await {
                write_budget.jobs.fetch_sub(1, Ordering::AcqRel);
                write_budget.bytes.fetch_sub(bytes, Ordering::AcqRel);
                if let PtyWriteJob::Input(data) = job {
                    echo_state.lock().expect("state").append(&data);
                    echo_notify.notify_waiters();
                }
            }
        });

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(256);
        let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(64);
        let retired = Arc::new(AtomicBool::new(false));
        let cli_task = tokio::spawn(async move {
            pump_client_stream(cli_r, cli_w, cmd_rx, ctrl_rx, event_tx, retired).await;
        });

        let paste_len = 24 * 1024;
        let paste = vec![b'P'; paste_len];
        let send_task = tokio::spawn(async move {
            for chunk in paste.chunks(2048) {
                cmd_tx
                    .send(SidecarCommand::Input(chunk.to_vec()))
                    .await
                    .expect("send paste chunk");
            }
            cmd_tx
        });

        let mut echoed = 0usize;
        let collect = tokio::time::timeout(Duration::from_secs(5), async {
            while echoed < paste_len {
                match event_rx.recv().await {
                    Some(SidecarEvent::Output { bytes, .. }) => echoed += bytes.len(),
                    Some(SidecarEvent::ReplayEnd { .. }) => {}
                    other => panic!("unexpected event during echoing paste: {other:?}"),
                }
            }
        })
        .await;
        assert!(
            collect.is_ok(),
            "24 KiB echoing paste timed out / deadlocked"
        );
        let cmd_tx = send_task.await.unwrap();

        // Abruptly cancel server side without sending DetachAck -> Detach must
        // report `false` (unsealed), never fabricate `true`.
        let _ = cancel_tx.send(());
        srv_task.await.unwrap();
        let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
        let _ = ctrl_tx.send(SidecarControl::Detach(ack_tx));
        let acked = tokio::task::spawn_blocking(move || {
            ack_rx.recv_timeout(Duration::from_secs(3)).unwrap_or(false)
        })
        .await
        .unwrap();
        assert!(
            !acked,
            "transport close without DetachAck must report false"
        );

        drop(ctrl_tx);
        drop(cmd_tx);
        cli_task.await.unwrap();
        echo_task.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn default_shell_empty_argv_spawns_and_echoes_over_sidecar() {
        let dir = tempfile::Builder::new()
            .prefix("chan-def-")
            .tempdir_in("/tmp")
            .unwrap();
        let sock_dir = dir.path().join("rt");
        let (incarnation, endpoint) = allocate_incarnation_endpoint(&sock_dir).unwrap();
        let mut spec = test_spec(256 * 1024);
        spec.argv = Vec::new();
        spec.cwd = dir.path().to_path_buf();
        spec.endpoint = endpoint.clone();
        spec.incarnation = incarnation.clone();
        spec.env.insert("TERM".into(), "xterm-256color".into());
        spec.env.insert("SHELL".into(), "/bin/sh".into());

        let (ready, runtime) = setup_shim_runtime(spec)
            .await
            .expect("empty argv default shell must spawn cleanly");
        assert!(matches!(
            ready,
            ShimReady::Ok {
                child_pid: Some(_),
                ..
            }
        ));

        let rt_task = tokio::spawn(async move {
            runtime.run().await;
        });

        let expected = SidecarExpectedIdentity {
            library_id: "lib-test".into(),
            tenant_id: Some("/api/ws".into()),
            session_id: Some("sid-test".into()),
            incarnation: Some(incarnation),
        };
        let (mut conn, _hello) = connect_and_attach_blocking(
            &tokio::runtime::Handle::current(),
            &endpoint,
            &expected,
            1,
            0,
        )
        .expect("attach to default-shell shim");

        conn.cmd_tx
            .send(SidecarCommand::Input(b"echo DEFAULT_SHELL_OK\n".to_vec()))
            .await
            .expect("send echo");

        let mut collected = String::new();
        let found = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = conn.event_rx.recv().await {
                if let SidecarEvent::Output { bytes, .. }
                | SidecarEvent::ReplayChunk { bytes, .. } = ev
                {
                    collected.push_str(&String::from_utf8_lossy(&bytes));
                    if collected.contains("DEFAULT_SHELL_OK") {
                        return true;
                    }
                }
            }
            false
        })
        .await;
        assert!(
            matches!(found, Ok(true)),
            "expected DEFAULT_SHELL_OK from default shell, got: {collected:?}"
        );

        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        conn.ctrl_tx
            .send(SidecarControl::Close {
                grace_ms: 1500,
                done: done_tx,
            })
            .expect("send Close");
        let exit = tokio::task::spawn_blocking(move || {
            done_rx.recv_timeout(Duration::from_secs(5)).ok().flatten()
        })
        .await
        .unwrap();
        assert!(exit.is_some(), "expected real Exit on Close");
        tokio::time::timeout(Duration::from_secs(5), rt_task)
            .await
            .expect("shim runtime exits after Close")
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn natural_exit_with_held_slave_completes_within_bounded_eof() {
        let dir = tempfile::Builder::new()
            .prefix("chan-eof-")
            .tempdir_in("/tmp")
            .unwrap();
        let sock_dir = dir.path().join("rt");
        let (incarnation, endpoint) = allocate_incarnation_endpoint(&sock_dir).unwrap();
        let mut spec = test_spec(256 * 1024);
        spec.argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "sleep 4 & echo BYE_HELD_SLAVE; exit 0".into(),
        ];
        spec.cwd = dir.path().to_path_buf();
        spec.endpoint = endpoint.clone();
        spec.incarnation = incarnation.clone();

        let (_ready, runtime) = setup_shim_runtime(spec)
            .await
            .expect("spawn held-slave test");
        let rt_task = tokio::spawn(async move {
            runtime.run().await;
        });

        let expected = SidecarExpectedIdentity {
            library_id: "lib-test".into(),
            tenant_id: Some("/api/ws".into()),
            session_id: Some("sid-test".into()),
            incarnation: Some(incarnation),
        };
        let (mut conn, _hello) = connect_and_attach_blocking(
            &tokio::runtime::Handle::current(),
            &endpoint,
            &expected,
            1,
            0,
        )
        .expect("attach to held-slave shim");

        let started = Instant::now();
        let mut collected = String::new();
        let mut exit_seen = None;
        let outcome = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(ev) = conn.event_rx.recv().await {
                match ev {
                    SidecarEvent::Output { bytes, .. }
                    | SidecarEvent::ReplayChunk { bytes, .. } => {
                        collected.push_str(&String::from_utf8_lossy(&bytes));
                    }
                    SidecarEvent::Exit(exit) => {
                        exit_seen = Some(exit);
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await;
        assert!(
            outcome.is_ok(),
            "natural exit with held slave fd hung past bounded EOF drain"
        );
        assert!(
            started.elapsed() < Duration::from_millis(2500),
            "expected exit well before 4s background sleep, took {:?}",
            started.elapsed()
        );
        assert!(
            collected.contains("BYE_HELD_SLAVE"),
            "missing final output before exit: {collected:?}"
        );
        assert_eq!(exit_seen.and_then(|e| e.code), Some(0));
        tokio::time::timeout(Duration::from_secs(3), rt_task)
            .await
            .expect("shim runtime exits after natural Exit")
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn reap_detached_shim_child_leaves_no_zombies_and_confirms_exit() {
        let child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn short-lived child");
        let pid = child.id();
        let ctime = chan_workspace::daemon_lock::process_creation_time(pid).unwrap_or(0);
        reap_detached_shim_child(child);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if chan_workspace::daemon_lock::process_exit_confirmed(pid, ctime) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("detached child pid {pid} was not reaped (zombie leaked)");
    }

    #[test]
    fn dsr_fallback_tracker_handles_grace_frontend_cancel_stale_reply_and_split_reads() {
        let t0 = Instant::now();
        let mut dsr = DsrFallbackTracker::default();
        assert_eq!(dsr.next_deadline(), None);
        assert_eq!(dsr.take_due(t0), None);

        // Split across two reads: ESC[ then 6n must arm.
        assert!(!dsr.observe_output(b"prompt\x1b[", t0));
        assert_eq!(dsr.next_deadline(), None);
        assert!(dsr.observe_output(b"6n", t0));
        assert_eq!(dsr.next_deadline(), Some(t0 + DSR_ANSWER_GRACE));
        assert_eq!(dsr.take_due(t0 + Duration::from_millis(149)), None);
        assert_eq!(dsr.take_due(t0 + DSR_ANSWER_GRACE), Some(DSR_CURSOR_REPORT));
        // Consumed once.
        assert_eq!(dsr.take_due(t0 + Duration::from_secs(1)), None);

        // Attached frontend CPR cancels pending fallback.
        let t1 = t0 + Duration::from_secs(2);
        assert!(dsr.observe_output(DSR_CURSOR_QUERY, t1));
        dsr.observe_input(b"\x1b[12;34R", t1 + Duration::from_millis(10));
        assert_eq!(dsr.next_deadline(), None);
        assert_eq!(dsr.take_due(t1 + Duration::from_secs(1)), None);

        // An older CPR never suppresses a later query.
        let t2 = t1 + Duration::from_secs(2);
        assert!(dsr.observe_output(DSR_CURSOR_QUERY, t2));
        assert_eq!(dsr.take_due(t2 + DSR_ANSWER_GRACE), Some(DSR_CURSOR_REPORT));
    }

    #[cfg(windows)]
    #[test]
    fn neutral_shim_cwd_resolves_to_system_root() {
        let cwd = neutral_shim_cwd();
        assert!(
            cwd.is_dir(),
            "neutral shim cwd must exist: {}",
            cwd.display()
        );
        if let Some(sysroot) = std::env::var_os("SystemRoot").filter(|v| !v.is_empty()) {
            assert_eq!(cwd, PathBuf::from(sysroot));
        }
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn windows_locator_enumeration_conpty_dsr_and_blocked_write_supersede() {
        let dir = tempfile::tempdir().unwrap();
        let (inc1, ep1) = allocate_incarnation_endpoint(dir.path()).unwrap();
        let (inc2, ep2) = allocate_incarnation_endpoint(dir.path()).unwrap();
        assert_ne!(inc1, inc2);
        assert_ne!(ep1, ep2);
        assert!(ep1.starts_with(r"\\.\pipe\chan-pty-"));

        let mut spec = test_spec(256 * 1024);
        spec.argv = vec![
            "powershell.exe".into(),
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-Command".into(),
            "$pad = 'X' * 2048; [Console]::WriteLine('WIN_SHIM_READY'); $i = 0; while ($true) { $i++; [Console]::WriteLine(\"WIN_TICK_${i}_$pad\"); Start-Sleep -Milliseconds 15 }".into(),
        ];
        spec.cwd = dir.path().to_path_buf();
        spec.endpoint = ep1.clone();
        spec.incarnation = inc1.clone();
        for (k, v) in std::env::vars() {
            spec.env.insert(k, v);
        }

        let (ready, runtime) = setup_shim_runtime(spec)
            .await
            .expect("spawn Windows ConPTY shim");
        assert!(matches!(
            ready,
            ShimReady::Ok {
                child_pid: Some(_),
                ..
            }
        ));

        let rt_task = tokio::spawn(async move {
            runtime.run().await;
        });

        // Verify Windows named-pipe enumeration discovers the live shim pipe.
        let discovered = enumerate_live_endpoints(dir.path());
        assert!(
            discovered.contains(&ep1),
            "enumerate_live_endpoints missed {ep1}: {discovered:?}"
        );

        let expected = SidecarExpectedIdentity {
            library_id: "lib-test".into(),
            tenant_id: Some("/api/ws".into()),
            session_id: Some("sid-test".into()),
            incarnation: Some(inc1.clone()),
        };

        // Epoch 1 attaches directly over a raw named-pipe client (no
        // background pump draining the pipe) and reads until WIN_SHIM_READY
        // (proving single-owner 150ms ConPTY DSR answered ConPTY's startup
        // ESC[6n without a frontend), then wedges completely without reading
        // while the child floods >128 KiB to fill the pipe buffer.
        let ClientStream::Windows(mut raw_cli1) = connect_verified_client(&ep1)
            .await
            .expect("epoch 1 raw connect");
        let mut reader1 = FrameReader::new();
        let hello1 = reader1
            .read_frame(&mut raw_cli1)
            .await
            .expect("epoch 1 hello");
        assert!(matches!(hello1, SidecarFrame::Hello(_)));
        write_frame_async(
            &mut raw_cli1,
            &SidecarFrame::Attach {
                version: SIDECAR_PROTOCOL_VERSION,
                epoch: 1,
                since_pty_seq: 0,
            },
        )
        .await
        .expect("epoch 1 attach");

        let mut seen1 = String::new();
        let got_ready = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match reader1.read_frame(&mut raw_cli1).await {
                    Ok(SidecarFrame::Output { bytes, .. } | SidecarFrame::Replay { bytes, .. }) => {
                        seen1.push_str(&String::from_utf8_lossy(&bytes));
                        if seen1.contains("WIN_SHIM_READY") {
                            return true;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => return false,
                }
            }
        })
        .await;
        assert!(
            matches!(got_ready, Ok(true)),
            "expected WIN_SHIM_READY via ConPTY DSR fallback, got: {seen1:?}"
        );

        // Stop reading `raw_cli1` so the ConPTY flood fills the Windows pipe
        // buffer and genuinely blocks the shim's write future on epoch 1.
        tokio::time::sleep(Duration::from_millis(600)).await;

        // Attach epoch 2 on the standby named-pipe instance and verify prompt
        // supersession + explicit disconnect() of wedged epoch 1.
        let (mut conn2, _hello2) =
            connect_and_attach_blocking(&tokio::runtime::Handle::current(), &ep1, &expected, 2, 0)
                .expect("epoch 2 supersede attach");

        let mut seen2 = String::new();
        let got_tick = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(ev) = conn2.event_rx.recv().await {
                if let SidecarEvent::Output { bytes, .. }
                | SidecarEvent::ReplayChunk { bytes, .. } = ev
                {
                    seen2.push_str(&String::from_utf8_lossy(&bytes));
                    if seen2.contains("WIN_TICK_") {
                        return true;
                    }
                }
            }
            false
        })
        .await;
        assert!(
            matches!(got_tick, Ok(true)),
            "epoch 2 did not receive live WIN_TICK after superseding wedged epoch 1: {seen2:?}"
        );

        // Verify wedged epoch 1 observes broken/disconnected pipe promptly.
        let wedged_err = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match reader1.read_frame(&mut raw_cli1).await {
                    Ok(_) => continue,
                    Err(err) => return err,
                }
            }
        })
        .await;
        assert!(
            wedged_err.is_ok(),
            "wedged epoch 1 client should observe pipe disconnect promptly after supersede"
        );
        drop(raw_cli1);

        // Close via priority control lane and verify real Exit + shim shutdown.
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        conn2
            .ctrl_tx
            .send(SidecarControl::Close {
                grace_ms: 1500,
                done: done_tx,
            })
            .expect("send Close on epoch 2");
        let exit = tokio::task::spawn_blocking(move || {
            done_rx.recv_timeout(Duration::from_secs(8)).ok().flatten()
        })
        .await
        .unwrap();
        assert!(exit.is_some(), "expected real Exit on Windows Close");
        drop(conn2);
        tokio::time::timeout(Duration::from_secs(8), rt_task)
            .await
            .expect("Windows shim runtime exits after Close")
            .unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_accept_loop_recovers_after_failed_connect() {
        use tokio::net::windows::named_pipe::ServerOptions;

        let dir = tempfile::tempdir().unwrap();
        let (_inc, endpoint) = allocate_incarnation_endpoint(dir.path()).unwrap();
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(true).reject_remote_clients(true);
        let first = chan_winpipe::create_owner_only(&opts, &endpoint).unwrap();
        // Force the initial pipe handle into a disconnected/error state so
        // `next.connect()` fails on the first accept_next_listener call.
        let _ = first.disconnect();
        let mut listener = ShimListener::Windows {
            pipe_name: endpoint.clone(),
            next: first,
        };

        // Trigger a quick client open+drop race and verify a subsequent real
        // client connects cleanly after accept_next_listener re-arms standby.
        let ep_for_client = endpoint.clone();
        let client_task = tokio::spawn(async move {
            let mut stream = connect_verified_client(&ep_for_client).await.unwrap();
            let (tag, _payload) = read_client_raw(&mut stream).await.unwrap();
            assert_eq!(tag, TAG_HELLO);
        });

        let mut accepted = None;
        for _ in 0..4 {
            match tokio::time::timeout(Duration::from_secs(3), accept_next_listener(&mut listener))
                .await
            {
                Ok(Ok(stream)) => {
                    accepted = Some(stream);
                    break;
                }
                Ok(Err(_)) => continue,
                Err(_) => break,
            }
        }
        let mut stream = accepted.expect("accept_next_listener should recover and accept client");
        let spec = test_spec(MAX_DATA_CHUNK_BYTES);
        let ring = ShimRingState::new(&spec);
        let prefix = HelloPrefix {
            version: SIDECAR_PROTOCOL_VERSION,
            library_id: "lib-test".into(),
            tenant_id: "/api/ws".into(),
            session_id: "sid-test".into(),
            incarnation: "0123456789abcdef".into(),
            shim_pid: std::process::id(),
            shim_creation_time: 0,
        };
        let hello = ring.hello_frame(&prefix, None, 0);
        write_accepted_frame(&mut stream, &SidecarFrame::Hello(Box::new(hello)))
            .await
            .unwrap();
        client_task.await.unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_non_inheritable_listener_is_not_held_by_spawned_child() {
        let listener = crate::devserver::bind_non_inheritable_tcp_listener(
            std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        )
        .await
        .unwrap();
        let addr = listener.local_addr().unwrap();

        // Spawn a live child with piped stdio (forcing Rust's `CreateProcessW`
        // `bInheritHandles = TRUE` path, identical to `spawn_shim_process`)
        // while the listener is bound, then drop the listener and verify the
        // exact same address can be rebound immediately while the child lives.
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "findstr ."])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = chan_workspace::daemon_lock::spawn_without_inheriting_stdio(&mut cmd)
            .expect("spawn child with piped stdio");
        let child_stdin = child.stdin.take().expect("child stdin");

        drop(listener);
        let rebound = crate::devserver::bind_non_inheritable_tcp_listener(addr).await;
        drop(child_stdin);
        let _ = child.kill();
        let _ = child.wait();

        assert!(
            rebound.is_ok(),
            "spawned child must not inherit devserver TcpListener handle on {addr}: {:?}",
            rebound.err()
        );
    }

    #[tokio::test]
    async fn oversized_paste_over_1mib_chunks_cleanly_without_disconnecting_shell() {
        let spec = test_spec(2 * 1024 * 1024);
        let state = Arc::new(Mutex::new(ShimRingState::new(&spec)));
        let ring_notify = Arc::new(Notify::new());
        let meta_notify = Arc::new(Notify::new());
        let exit_notify = Arc::new(Notify::new());
        let eof_notify = Arc::new(Notify::new());
        let (write_tx, mut write_rx, write_budget) = PtyWriteQueue::new();
        let (done_tx, _done_rx) = tokio::sync::mpsc::unbounded_channel();
        let (shutdown_tx, _shutdown_rx) = oneshot::channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();

        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let (mut srv_r, mut srv_w) = tokio::io::split(server_io);
        let (cli_r, cli_w) = tokio::io::split(client_io);

        let ctx = ControllerTaskCtx {
            epoch: 1,
            active_epoch: Arc::new(AtomicU64::new(1)),
            replay: ReplaySnapshot {
                start: 0,
                end: 0,
                lossy: false,
                alt_screen: false,
                private_modes: vec![],
                vt_tail: vec![],
                bytes: vec![],
            },
            hello_meta: (None, None),
            state: state.clone(),
            ring_notify: ring_notify.clone(),
            meta_notify,
            exit_notify,
            eof_notify,
            write_tx,
            child_pid: None,
            child_creation_time: 0,
            child_killer: Arc::new(Mutex::new(None)),
            master_holder: Arc::new(Mutex::new(None)),
            #[cfg(unix)]
            master_fd: None,
            done_tx,
            shutdown_tx: Arc::new(Mutex::new(Some(shutdown_tx))),
            cancel_rx,
        };
        let srv_task = tokio::spawn(async move {
            run_attached_io(&mut srv_r, &mut srv_w, ctx).await;
        });

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(64);
        let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(64);
        let retired = Arc::new(AtomicBool::new(false));
        let cli_task = tokio::spawn(async move {
            pump_client_stream(cli_r, cli_w, cmd_rx, ctrl_rx, event_tx, retired).await;
        });

        let paste_len = 1_200_000usize;
        let marker = b"AFTER_LARGE_PASTE_OK\n";
        let expected_total = paste_len + marker.len();

        let collector = tokio::spawn(async move {
            let mut got = Vec::with_capacity(expected_total);
            while got.len() < expected_total {
                let (_epoch, bytes, job) = write_rx.recv().await.expect("write_rx open");
                write_budget.jobs.fetch_sub(1, Ordering::AcqRel);
                write_budget.bytes.fetch_sub(bytes, Ordering::AcqRel);
                if let PtyWriteJob::Input(data) = job {
                    got.extend_from_slice(&data);
                }
            }
            got
        });

        cmd_tx
            .send(SidecarCommand::Input(vec![b'X'; paste_len]))
            .await
            .expect("send >1MiB paste");
        cmd_tx
            .send(SidecarCommand::Input(marker.to_vec()))
            .await
            .expect("send follow-up command");

        let received = tokio::time::timeout(Duration::from_secs(10), collector)
            .await
            .expect("timed out collecting >1MiB paste")
            .unwrap();
        assert_eq!(received.len(), expected_total);
        assert!(received[..paste_len].iter().all(|&b| b == b'X'));
        assert_eq!(&received[paste_len..], marker);

        let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
        ctrl_tx.send(SidecarControl::Detach(ack_tx)).unwrap();
        let acked = tokio::task::spawn_blocking(move || {
            ack_rx.recv_timeout(Duration::from_secs(5)).unwrap()
        })
        .await
        .unwrap();
        assert!(acked, "connection must stay healthy after >1MiB paste");

        drop(ctrl_tx);
        drop(cmd_tx);
        srv_task.await.unwrap();
        cli_task.await.unwrap();
        while let Ok(ev) = event_rx.try_recv() {
            assert!(
                !matches!(ev, SidecarEvent::Disconnected(_)),
                "unexpected disconnect after >1MiB paste: {ev:?}"
            );
        }
    }

    #[tokio::test]
    async fn saturated_input_queue_emits_visible_rejection_while_close_remains_independent() {
        let spec = test_spec(256 * 1024);
        let state = Arc::new(Mutex::new(ShimRingState::new(&spec)));
        let ring_notify = Arc::new(Notify::new());
        let meta_notify = Arc::new(Notify::new());
        let exit_notify = Arc::new(Notify::new());
        let eof_notify = Arc::new(Notify::new());
        // Intentionally hold `_write_rx` without draining to simulate a paused child.
        let (write_tx, _write_rx, _write_budget) = PtyWriteQueue::new();
        let (done_tx, _done_rx) = tokio::sync::mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();

        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let (mut srv_r, mut srv_w) = tokio::io::split(server_io);
        let (cli_r, cli_w) = tokio::io::split(client_io);

        let ctx = ControllerTaskCtx {
            epoch: 1,
            active_epoch: Arc::new(AtomicU64::new(1)),
            replay: ReplaySnapshot {
                start: 0,
                end: 0,
                lossy: false,
                alt_screen: false,
                private_modes: vec![],
                vt_tail: vec![],
                bytes: vec![],
            },
            hello_meta: (None, None),
            state: state.clone(),
            ring_notify,
            meta_notify,
            exit_notify: exit_notify.clone(),
            eof_notify: eof_notify.clone(),
            write_tx,
            child_pid: None,
            child_creation_time: 0,
            child_killer: Arc::new(Mutex::new(None)),
            master_holder: Arc::new(Mutex::new(None)),
            #[cfg(unix)]
            master_fd: None,
            done_tx,
            shutdown_tx: Arc::new(Mutex::new(Some(shutdown_tx))),
            cancel_rx,
        };
        let srv_task = tokio::spawn(async move {
            run_attached_io(&mut srv_r, &mut srv_w, ctx).await;
        });

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(128);
        let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(128);
        let retired = Arc::new(AtomicBool::new(false));
        let cli_task = tokio::spawn(async move {
            pump_client_stream(cli_r, cli_w, cmd_rx, ctrl_rx, event_tx, retired).await;
        });

        // Push >4 MiB (> MAX_PTY_WRITE_BYTES) while write_rx is stalled.
        for _ in 0..72 {
            cmd_tx
                .send(SidecarCommand::Input(vec![b'Z'; MAX_DATA_CHUNK_BYTES]))
                .await
                .unwrap();
        }

        let mut saw_rejection = false;
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = event_rx.recv().await {
                match ev {
                    SidecarEvent::InputRejected(_) => {
                        saw_rejection = true;
                        break;
                    }
                    SidecarEvent::Disconnected(err) => {
                        panic!("saturation must reject visibly without disconnecting: {err}");
                    }
                    _ => {}
                }
            }
        })
        .await;
        assert!(
            saw_rejection,
            "expected visible SidecarEvent::InputRejected on backlog > 4 MiB"
        );

        // Close must remain independent even while the PTY write queue is saturated.
        let exit_state = state.clone();
        let exit_n = exit_notify.clone();
        let eof_n = eof_notify.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            {
                let mut g = exit_state.lock().unwrap();
                g.exited = Some(ShimExit {
                    code: Some(0),
                    signal: None,
                    signal_name: None,
                });
                g.reader_eof = true;
            }
            exit_n.notify_waiters();
            eof_n.notify_waiters();
        });
        let (close_tx, close_rx) = std::sync::mpsc::sync_channel(1);
        ctrl_tx
            .send(SidecarControl::Close {
                grace_ms: 500,
                done: close_tx,
            })
            .unwrap();
        let exit = tokio::task::spawn_blocking(move || {
            close_rx.recv_timeout(Duration::from_secs(5)).ok().flatten()
        })
        .await
        .unwrap();
        assert!(
            exit.is_some(),
            "Close must complete while write queue is saturated"
        );
        let _ = shutdown_rx.await;
        drop(ctrl_tx);
        drop(cmd_tx);
        srv_task.await.unwrap();
        cli_task.await.unwrap();
    }

    #[tokio::test]
    async fn full_event_queue_delivers_exit_reliably_and_slow_consumer_laps_without_disconnect() {
        let spec = test_spec(512 * 1024);
        let state = Arc::new(Mutex::new(ShimRingState::new(&spec)));
        let ring_notify = Arc::new(Notify::new());
        let meta_notify = Arc::new(Notify::new());
        let exit_notify = Arc::new(Notify::new());
        let eof_notify = Arc::new(Notify::new());
        let (write_tx, _write_rx, _write_budget) = PtyWriteQueue::new();
        let (done_tx, _done_rx) = tokio::sync::mpsc::unbounded_channel();
        let (shutdown_tx, _shutdown_rx) = oneshot::channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();

        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let (mut srv_r, mut srv_w) = tokio::io::split(server_io);
        let (cli_r, cli_w) = tokio::io::split(client_io);

        let ctx = ControllerTaskCtx {
            epoch: 1,
            active_epoch: Arc::new(AtomicU64::new(1)),
            replay: ReplaySnapshot {
                start: 0,
                end: 0,
                lossy: false,
                alt_screen: false,
                private_modes: vec![],
                vt_tail: vec![],
                bytes: vec![],
            },
            hello_meta: (None, None),
            state: state.clone(),
            ring_notify: ring_notify.clone(),
            meta_notify,
            exit_notify: exit_notify.clone(),
            eof_notify: eof_notify.clone(),
            write_tx,
            child_pid: None,
            child_creation_time: 0,
            child_killer: Arc::new(Mutex::new(None)),
            master_holder: Arc::new(Mutex::new(None)),
            #[cfg(unix)]
            master_fd: None,
            done_tx,
            shutdown_tx: Arc::new(Mutex::new(Some(shutdown_tx))),
            cancel_rx,
        };
        let srv_task = tokio::spawn(async move {
            run_attached_io(&mut srv_r, &mut srv_w, ctx).await;
        });

        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(16);
        let (_ctrl_tx, ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
        // Tiny capacity = 2 so output fills every slot while the consumer stalls.
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(2);
        let retired = Arc::new(AtomicBool::new(false));
        let cli_task = tokio::spawn(async move {
            pump_client_stream(cli_r, cli_w, cmd_rx, ctrl_rx, event_tx, retired).await;
        });

        // Push multiple output chunks including alt-screen + bracketed paste while
        // the consumer is stalled > CLIENT_OUTPUT_PACE_BUDGET (200ms).
        for i in 0..8 {
            {
                let mut g = state.lock().unwrap();
                if i == 4 {
                    g.append(b"\x1b[?1049h\x1b[?2004hMODE_IN_OVERFLOW\n");
                } else {
                    g.append(&vec![b'O'; 1024]);
                }
            }
            ring_notify.notify_waiters();
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        tokio::time::sleep(Duration::from_millis(350)).await;

        // Emit natural Exit while the bounded event queue is completely full.
        {
            let mut g = state.lock().unwrap();
            g.exited = Some(ShimExit {
                code: Some(7),
                signal: None,
                signal_name: None,
            });
            g.reader_eof = true;
        }
        exit_notify.notify_waiters();
        eof_notify.notify_waiters();

        let mut saw_lapped_modes = false;
        let mut exit_code = None;
        let res = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = event_rx.recv().await {
                match ev {
                    SidecarEvent::Lapped {
                        alt_screen: true,
                        private_modes,
                        ..
                    } if private_modes.contains(&2004) => {
                        saw_lapped_modes = true;
                    }
                    SidecarEvent::Exit(info) => {
                        exit_code = info.code;
                        break;
                    }
                    SidecarEvent::Disconnected(err) => {
                        panic!("slow consumer must lap and resync, not disconnect: {err}");
                    }
                    _ => {}
                }
            }
        })
        .await;
        assert!(
            res.is_ok(),
            "timed out waiting for Exit on full event queue"
        );
        assert!(
            saw_lapped_modes,
            "expected SidecarEvent::Lapped carrying alt_screen=true and mode 2004"
        );
        assert_eq!(
            exit_code,
            Some(7),
            "Exit must be delivered reliably on full queue"
        );
        srv_task.await.unwrap();
        cli_task.await.unwrap();
    }

    #[tokio::test]
    async fn initial_fg_pgrp_change_resize_fifo_and_concurrent_detach_work() {
        let spec = test_spec(256 * 1024);
        let state = Arc::new(Mutex::new(ShimRingState::new(&spec)));
        {
            let mut g = state.lock().unwrap();
            // Simulate a foreground change that happened after Hello was sampled.
            g.fg_pgrp = Some(222);
            g.echo = Some(false);
        }
        let ring_notify = Arc::new(Notify::new());
        let meta_notify = Arc::new(Notify::new());
        let exit_notify = Arc::new(Notify::new());
        let eof_notify = Arc::new(Notify::new());
        let (write_tx, mut write_rx, write_budget) = PtyWriteQueue::new();
        let (done_tx, _done_rx) = tokio::sync::mpsc::unbounded_channel();
        let (shutdown_tx, _shutdown_rx) = oneshot::channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();

        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let (mut srv_r, mut srv_w) = tokio::io::split(server_io);
        let (cli_r, cli_w) = tokio::io::split(client_io);

        let ctx = ControllerTaskCtx {
            epoch: 1,
            active_epoch: Arc::new(AtomicU64::new(1)),
            replay: ReplaySnapshot {
                start: 0,
                end: 0,
                lossy: false,
                alt_screen: false,
                private_modes: vec![],
                vt_tail: vec![],
                bytes: vec![],
            },
            // Hello delivered earlier metadata (111, true).
            hello_meta: (Some(111), Some(true)),
            state,
            ring_notify,
            meta_notify,
            exit_notify,
            eof_notify,
            write_tx,
            child_pid: None,
            child_creation_time: 0,
            child_killer: Arc::new(Mutex::new(None)),
            master_holder: Arc::new(Mutex::new(None)),
            #[cfg(unix)]
            master_fd: None,
            done_tx,
            shutdown_tx: Arc::new(Mutex::new(Some(shutdown_tx))),
            cancel_rx,
        };
        let srv_task = tokio::spawn(async move {
            run_attached_io(&mut srv_r, &mut srv_w, ctx).await;
        });

        let writer_task = tokio::spawn(async move {
            while let Some((_epoch, bytes, job)) = write_rx.recv().await {
                write_budget.jobs.fetch_sub(1, Ordering::AcqRel);
                write_budget.bytes.fetch_sub(bytes, Ordering::AcqRel);
                if let PtyWriteJob::Resize { size, ack } = job {
                    let _ = ack.send(Ok(size));
                }
            }
        });

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(64);
        let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(64);
        let retired = Arc::new(AtomicBool::new(false));
        let cli_task = tokio::spawn(async move {
            pump_client_stream(cli_r, cli_w, cmd_rx, ctrl_rx, event_tx, retired).await;
        });

        // Send a burst of 6 resizes and check strict FIFO acknowledgement order.
        let expected_sizes: Vec<PtySize> = (0..6)
            .map(|i| PtySize {
                rows: 24 + i,
                cols: 80 + i * 2,
                pixel_width: 0,
                pixel_height: 0,
            })
            .collect();
        for size in &expected_sizes {
            cmd_tx.send(SidecarCommand::Resize(*size)).await.unwrap();
        }

        let mut got_meta = None;
        let mut got_sizes = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while got_meta.is_none() || got_sizes.len() < expected_sizes.len() {
                match event_rx.recv().await {
                    Some(SidecarEvent::PtyMeta { fg_pgrp, echo }) => {
                        got_meta = Some((fg_pgrp, echo));
                    }
                    Some(SidecarEvent::ResizeApplied(size)) => {
                        got_sizes.push(size);
                    }
                    Some(SidecarEvent::ReplayEnd { .. }) => {}
                    other => panic!("unexpected event: {other:?}"),
                }
            }
        })
        .await
        .expect("timed out waiting for initial PtyMeta and FIFO ResizeApplied");

        assert_eq!(got_meta, Some((Some(222), Some(false))));
        assert_eq!(got_sizes, expected_sizes);

        // Concurrent input stream while Detach fires must never strand pump_client_stream.
        let spam_tx = cmd_tx.clone();
        let spam_task = tokio::spawn(async move {
            for _ in 0..40 {
                if spam_tx
                    .send(SidecarCommand::Input(b"abc".to_vec()))
                    .await
                    .is_err()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        });
        let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
        ctrl_tx.send(SidecarControl::Detach(ack_tx)).unwrap();
        let acked = tokio::task::spawn_blocking(move || {
            ack_rx.recv_timeout(Duration::from_secs(5)).unwrap()
        })
        .await
        .unwrap();
        assert!(acked, "expected DetachAck during concurrent input");

        tokio::time::timeout(Duration::from_secs(3), cli_task)
            .await
            .expect("pump_client_stream must exit promptly after DetachAck")
            .unwrap();
        srv_task.await.unwrap();
        let _ = spam_task.await;
        writer_task.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn natural_exit_with_continuously_writing_descendant_completes_within_bounded_frontier() {
        let dir = tempfile::Builder::new()
            .prefix("chan-flood-")
            .tempdir_in("/tmp")
            .unwrap();
        let sock_dir = dir.path().join("rt");
        let (incarnation, endpoint) = allocate_incarnation_endpoint(&sock_dir).unwrap();
        let mut spec = test_spec(256 * 1024);
        spec.argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "(i=0; while [ $i -lt 350 ]; do printf SPAM; sleep 0.01; i=$((i+1)); done) & echo BYE_FLOOD; exit 0".into(),
        ];
        spec.cwd = dir.path().to_path_buf();
        spec.endpoint = endpoint.clone();
        spec.incarnation = incarnation.clone();

        let (_ready, runtime) = setup_shim_runtime(spec)
            .await
            .expect("spawn writing-descendant shim");
        let rt_task = tokio::spawn(async move {
            runtime.run().await;
        });

        let expected = SidecarExpectedIdentity {
            library_id: "lib-test".into(),
            tenant_id: Some("/api/ws".into()),
            session_id: Some("sid-test".into()),
            incarnation: Some(incarnation),
        };
        let (mut conn, _hello) = connect_and_attach_blocking(
            &tokio::runtime::Handle::current(),
            &endpoint,
            &expected,
            1,
            0,
        )
        .expect("attach to writing-descendant shim");

        let started = Instant::now();
        let mut exit_seen = None;
        let outcome = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(ev) = conn.event_rx.recv().await {
                if let SidecarEvent::Exit(exit) = ev {
                    exit_seen = Some(exit);
                    break;
                }
            }
        })
        .await;
        assert!(
            outcome.is_ok(),
            "continuously writing descendant defeated bounded natural-exit frontier"
        );
        assert!(
            started.elapsed() < Duration::from_millis(2500),
            "expected natural exit well before 3.5s flood finished, took {:?}",
            started.elapsed()
        );
        assert_eq!(exit_seen.and_then(|e| e.code), Some(0));
        tokio::time::timeout(Duration::from_secs(3), rt_task)
            .await
            .expect("shim runtime exits cleanly after bounded frontier")
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_epoch_is_fenced_and_detached_exit_grace_and_orphan_ttl_retire_shim() {
        // 1. Stale controller epoch is rejected while newer epoch takes over cleanly.
        let dir = tempfile::Builder::new()
            .prefix("chan-ep-")
            .tempdir_in("/tmp")
            .unwrap();
        let sock_dir = dir.path().join("rt");
        let (incarnation, endpoint) = allocate_incarnation_endpoint(&sock_dir).unwrap();
        let mut spec = test_spec(256 * 1024);
        spec.argv = vec!["/bin/sh".into(), "-c".into(), "cat".into()];
        spec.cwd = dir.path().to_path_buf();
        spec.endpoint = endpoint.clone();
        spec.incarnation = incarnation.clone();
        spec.orphan_ttl_secs = 1;
        spec.exit_grace_secs = 1;

        let (_ready, runtime) = setup_shim_runtime(spec).await.expect("spawn shim");
        let rt_task = tokio::spawn(async move {
            runtime.run().await;
        });

        let expected = SidecarExpectedIdentity {
            library_id: "lib-test".into(),
            tenant_id: Some("/api/ws".into()),
            session_id: Some("sid-test".into()),
            incarnation: Some(incarnation),
        };
        let (conn2, _hello2) = connect_and_attach_blocking(
            &tokio::runtime::Handle::current(),
            &endpoint,
            &expected,
            2,
            0,
        )
        .expect("epoch 2 attach");

        // Epoch 1 (stale) must be fenced by epoch 2 (either failing during
        // connect or receiving an immediate stale-epoch Disconnected before ReplayEnd).
        match connect_and_attach_blocking(
            &tokio::runtime::Handle::current(),
            &endpoint,
            &expected,
            1,
            0,
        ) {
            Err(_) => {}
            Ok((mut stale_conn, _)) => {
                let first =
                    tokio::time::timeout(Duration::from_secs(3), stale_conn.event_rx.recv())
                        .await
                        .expect("timed out waiting for stale-epoch refusal");
                assert!(
                    matches!(first, Some(SidecarEvent::Disconnected(ref msg)) if msg.contains("stale")),
                    "stale epoch 1 must receive stale-epoch Disconnected, got {first:?}"
                );
            }
        }

        // Detach epoch 2 and verify orphan TTL (1s) retires the detached shim.
        let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
        conn2.ctrl_tx.send(SidecarControl::Detach(ack_tx)).unwrap();
        let acked = tokio::task::spawn_blocking(move || {
            ack_rx.recv_timeout(Duration::from_secs(3)).unwrap()
        })
        .await
        .unwrap();
        assert!(acked);
        drop(conn2);
        tokio::time::timeout(Duration::from_secs(4), rt_task)
            .await
            .expect("orphan TTL must retire unattached shim")
            .unwrap();

        // 2. Child exiting while detached stays alive briefly for exit grace,
        //    then retires cleanly once exit_grace_secs expires.
        let (inc2, ep2) = allocate_incarnation_endpoint(&sock_dir).unwrap();
        let mut spec2 = test_spec(256 * 1024);
        spec2.argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "echo DONE_FAST; exit 0".into(),
        ];
        spec2.cwd = dir.path().to_path_buf();
        spec2.endpoint = ep2;
        spec2.incarnation = inc2;
        spec2.orphan_ttl_secs = 30;
        spec2.exit_grace_secs = 1;

        let (_ready2, runtime2) = setup_shim_runtime(spec2)
            .await
            .expect("spawn fast-exit shim");
        let rt_task2 = tokio::spawn(async move {
            runtime2.run().await;
        });
        tokio::time::timeout(Duration::from_secs(4), rt_task2)
            .await
            .expect("detached exit grace must retire exited shim")
            .unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_clean_terminal_frame_waits_for_delayed_reader_before_close() {
        use tokio::net::windows::named_pipe::ServerOptions;

        // 1. Clean Exit with a delayed Windows pipe reader: the server must
        //    NOT call DisconnectNamedPipe immediately after writing Exit, so a
        //    reader that wakes 200ms later still receives both ReplayEnd and
        //    Exit cleanly and shutdown fires only after the client closes.
        let dir = tempfile::tempdir().unwrap();
        let (_inc, endpoint) = allocate_incarnation_endpoint(dir.path()).unwrap();
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(true).reject_remote_clients(true);
        let server = chan_winpipe::create_owner_only(&opts, &endpoint).unwrap();

        let ep_cli = endpoint.clone();
        let connect_task = tokio::spawn(async move { connect_verified_client(&ep_cli).await });
        server.connect().await.unwrap();
        let ClientStream::Windows(mut client) = connect_task.await.unwrap().unwrap();

        let spec = test_spec(MAX_DATA_CHUNK_BYTES);
        let state = Arc::new(Mutex::new(ShimRingState::new(&spec)));
        {
            let mut guard = state.lock().unwrap();
            guard.append(b"FINAL_EXIT_BYTES");
            guard.exited = Some(ShimExit {
                code: Some(0),
                signal: None,
                signal_name: None,
            });
            guard.exited_at = Some(Instant::now() - FINAL_EOF_DRAIN_WAIT);
            guard.reader_eof = true;
        }
        let (write_tx, _write_rx, _write_budget) = PtyWriteQueue::new();
        let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        let ctx = ControllerTaskCtx {
            epoch: 1,
            active_epoch: Arc::new(AtomicU64::new(1)),
            replay: ReplaySnapshot {
                start: 0,
                end: 0,
                lossy: false,
                alt_screen: false,
                private_modes: vec![],
                vt_tail: vec![],
                bytes: vec![],
            },
            hello_meta: (None, None),
            state,
            ring_notify: Arc::new(Notify::new()),
            meta_notify: Arc::new(Notify::new()),
            exit_notify: Arc::new(Notify::new()),
            eof_notify: Arc::new(Notify::new()),
            write_tx,
            child_pid: None,
            child_creation_time: 0,
            child_killer: Arc::new(Mutex::new(None)),
            master_holder: Arc::new(Mutex::new(None)),
            done_tx,
            shutdown_tx: Arc::new(Mutex::new(Some(shutdown_tx))),
            cancel_rx,
        };
        let srv_task = tokio::spawn(run_attached_controller(
            AcceptedStream::Windows(server),
            ctx,
        ));

        // Delay the client reader so the server has already written Output +
        // Exit into the pipe buffer before the client begins consuming.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            shutdown_rx.try_recv().is_err(),
            "shim shutdown must wait for client consumption or drain bound"
        );

        let mut reader = FrameReader::new();
        let mut saw_output = Vec::new();
        let mut saw_exit = None;
        for _ in 0..8 {
            let frame =
                tokio::time::timeout(Duration::from_secs(3), reader.read_frame(&mut client))
                    .await
                    .expect("delayed client read timed out")
                    .expect("delayed client must not hit DisconnectNamedPipe");
            match frame {
                SidecarFrame::ReplayEnd { .. } => {}
                SidecarFrame::Output { bytes, .. } => saw_output.extend_from_slice(&bytes),
                SidecarFrame::Exit(exit) => {
                    saw_exit = Some(exit);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(saw_output, b"FINAL_EXIT_BYTES");
        assert_eq!(saw_exit.and_then(|e| e.code), Some(0));

        // Dropping the client pipe releases the server drain immediately and
        // fires shutdown + done_tx.
        drop(client);
        tokio::time::timeout(Duration::from_secs(2), srv_task)
            .await
            .expect("server controller finishes after client closes")
            .unwrap();
        assert!(shutdown_rx.try_recv().is_ok());
        assert_eq!(done_rx.try_recv().ok(), Some(1));

        // 2. Forced supersession via cancel_rx disconnects immediately without
        //    waiting the 2s clean-drain window.
        let (_inc2, endpoint2) = allocate_incarnation_endpoint(dir.path()).unwrap();
        let mut opts2 = ServerOptions::new();
        opts2.first_pipe_instance(true).reject_remote_clients(true);
        let server2 = chan_winpipe::create_owner_only(&opts2, &endpoint2).unwrap();
        let ep_cli2 = endpoint2.clone();
        let connect_task2 = tokio::spawn(async move { connect_verified_client(&ep_cli2).await });
        server2.connect().await.unwrap();
        let ClientStream::Windows(mut client2) = connect_task2.await.unwrap().unwrap();

        let state2 = Arc::new(Mutex::new(ShimRingState::new(&spec)));
        let (write_tx2, _write_rx2, _write_budget2) = PtyWriteQueue::new();
        let (done_tx2, _done_rx2) = tokio::sync::mpsc::unbounded_channel();
        let (shutdown_tx2, _shutdown_rx2) = oneshot::channel();
        let (cancel_tx2, cancel_rx2) = oneshot::channel();
        let ctx2 = ControllerTaskCtx {
            epoch: 2,
            active_epoch: Arc::new(AtomicU64::new(2)),
            replay: ReplaySnapshot {
                start: 0,
                end: 0,
                lossy: false,
                alt_screen: false,
                private_modes: vec![],
                vt_tail: vec![],
                bytes: vec![],
            },
            hello_meta: (None, None),
            state: state2,
            ring_notify: Arc::new(Notify::new()),
            meta_notify: Arc::new(Notify::new()),
            exit_notify: Arc::new(Notify::new()),
            eof_notify: Arc::new(Notify::new()),
            write_tx: write_tx2,
            child_pid: None,
            child_creation_time: 0,
            child_killer: Arc::new(Mutex::new(None)),
            master_holder: Arc::new(Mutex::new(None)),
            done_tx: done_tx2,
            shutdown_tx: Arc::new(Mutex::new(Some(shutdown_tx2))),
            cancel_rx: cancel_rx2,
        };
        let srv_task2 = tokio::spawn(run_attached_controller(
            AcceptedStream::Windows(server2),
            ctx2,
        ));
        let mut reader2 = FrameReader::new();
        let first = reader2.read_frame(&mut client2).await.unwrap();
        assert!(matches!(first, SidecarFrame::ReplayEnd { .. }));
        let _ = cancel_tx2.send(());
        tokio::time::timeout(Duration::from_millis(500), srv_task2)
            .await
            .expect("superseded controller disconnects immediately")
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(500), reader2.read_frame(&mut client2))
                .await
                .expect("disconnected client read returns promptly")
                .is_err(),
            "superseded client should observe pipe disconnect"
        );
    }

    #[tokio::test]
    async fn idle_shell_flushes_pending_lap_and_pty_meta_without_exit() {
        let spec = test_spec(512 * 1024);
        let state = Arc::new(Mutex::new(ShimRingState::new(&spec)));
        let ring_notify = Arc::new(Notify::new());
        let meta_notify = Arc::new(Notify::new());
        let exit_notify = Arc::new(Notify::new());
        let eof_notify = Arc::new(Notify::new());
        let (write_tx, _write_rx, _write_budget) = PtyWriteQueue::new();
        let (done_tx, _done_rx) = tokio::sync::mpsc::unbounded_channel();
        let (shutdown_tx, _shutdown_rx) = oneshot::channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();

        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let (mut srv_r, mut srv_w) = tokio::io::split(server_io);
        let (cli_r, cli_w) = tokio::io::split(client_io);

        let ctx = ControllerTaskCtx {
            epoch: 1,
            active_epoch: Arc::new(AtomicU64::new(1)),
            replay: ReplaySnapshot {
                start: 0,
                end: 0,
                lossy: false,
                alt_screen: false,
                private_modes: vec![],
                vt_tail: vec![],
                bytes: vec![],
            },
            hello_meta: (None, None),
            state: state.clone(),
            ring_notify: ring_notify.clone(),
            meta_notify: meta_notify.clone(),
            exit_notify,
            eof_notify,
            write_tx,
            child_pid: None,
            child_creation_time: 0,
            child_killer: Arc::new(Mutex::new(None)),
            master_holder: Arc::new(Mutex::new(None)),
            #[cfg(unix)]
            master_fd: None,
            done_tx,
            shutdown_tx: Arc::new(Mutex::new(Some(shutdown_tx))),
            cancel_rx,
        };
        let srv_task = tokio::spawn(async move {
            run_attached_io(&mut srv_r, &mut srv_w, ctx).await;
        });

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(16);
        let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
        // Tiny capacity = 2 so output fills the queue, triggering pending_lap,
        // and PtyMeta lands while full and must coalesce into pending_meta.
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(2);
        let retired = Arc::new(AtomicBool::new(false));
        let cli_task = tokio::spawn(async move {
            pump_client_stream(cli_r, cli_w, cmd_rx, ctrl_rx, event_tx, retired).await;
        });

        for i in 0..6 {
            {
                let mut g = state.lock().unwrap();
                if i == 3 {
                    g.append(b"\x1b[?1049h\x1b[?2004hIDLE_OVERFLOW\n");
                } else {
                    g.append(&vec![b'Q'; 512]);
                }
            }
            ring_notify.notify_waiters();
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        // Emit two PtyMeta updates while event_rx is still completely stalled,
        // then go completely idle (no more output, no Exit).
        {
            let mut g = state.lock().unwrap();
            g.fg_pgrp = Some(333);
            g.echo = Some(true);
        }
        meta_notify.notify_waiters();
        tokio::time::sleep(Duration::from_millis(50)).await;
        {
            let mut g = state.lock().unwrap();
            g.fg_pgrp = Some(444);
            g.echo = Some(false);
        }
        meta_notify.notify_waiters();
        tokio::time::sleep(Duration::from_millis(350)).await;

        // Now start draining event_rx on the idle open connection: both the
        // coalesced Lapped event and the latest PtyMeta(444, false) MUST arrive
        // without injecting Exit or any new shell output.
        let mut saw_lap = false;
        let mut latest_meta = None;
        tokio::time::timeout(Duration::from_secs(3), async {
            while !saw_lap || latest_meta != Some((Some(444), Some(false))) {
                match event_rx.recv().await {
                    Some(SidecarEvent::Lapped {
                        alt_screen: true,
                        private_modes,
                        ..
                    }) if private_modes.contains(&2004) => {
                        saw_lap = true;
                    }
                    Some(SidecarEvent::PtyMeta { fg_pgrp, echo }) => {
                        latest_meta = Some((fg_pgrp, echo));
                    }
                    Some(SidecarEvent::Disconnected(err)) => {
                        panic!("idle drain must not disconnect: {err}");
                    }
                    Some(_) => {}
                    None => break,
                }
            }
        })
        .await
        .expect("timed out waiting for idle pending_lap + pending_meta flush");
        assert!(saw_lap);
        assert_eq!(latest_meta, Some((Some(444), Some(false))));

        drop(ctrl_tx);
        drop(cmd_tx);
        srv_task.await.unwrap();
        cli_task.await.unwrap();
    }

    #[tokio::test]
    async fn chunked_paste_and_sequence_rejection_never_admits_trailing_chunks_or_enter() {
        let spec = test_spec(256 * 1024);
        let state = Arc::new(Mutex::new(ShimRingState::new(&spec)));
        let ring_notify = Arc::new(Notify::new());
        let meta_notify = Arc::new(Notify::new());
        let exit_notify = Arc::new(Notify::new());
        let eof_notify = Arc::new(Notify::new());
        let (write_tx, mut write_rx, write_budget) = PtyWriteQueue::new();
        let (done_tx, _done_rx) = tokio::sync::mpsc::unbounded_channel();
        let (shutdown_tx, _shutdown_rx) = oneshot::channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();

        // Pre-fill backlog to within 1 chunk of MAX_PENDING_PTY_WRITE_BYTES while paused.
        let prefill_chunks = (MAX_PENDING_PTY_WRITE_BYTES / MAX_DATA_CHUNK_BYTES) - 1;
        for _ in 0..prefill_chunks {
            assert!(write_tx.enqueue(1, PtyWriteJob::Input(vec![b'P'; MAX_DATA_CHUNK_BYTES])));
        }

        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let (mut srv_r, mut srv_w) = tokio::io::split(server_io);
        let (cli_r, cli_w) = tokio::io::split(client_io);

        let ctx = ControllerTaskCtx {
            epoch: 1,
            active_epoch: Arc::new(AtomicU64::new(1)),
            replay: ReplaySnapshot {
                start: 0,
                end: 0,
                lossy: false,
                alt_screen: false,
                private_modes: vec![],
                vt_tail: vec![],
                bytes: vec![],
            },
            hello_meta: (None, None),
            state,
            ring_notify,
            meta_notify,
            exit_notify,
            eof_notify,
            write_tx: write_tx.clone(),
            child_pid: None,
            child_creation_time: 0,
            child_killer: Arc::new(Mutex::new(None)),
            master_holder: Arc::new(Mutex::new(None)),
            #[cfg(unix)]
            master_fd: None,
            done_tx,
            shutdown_tx: Arc::new(Mutex::new(Some(shutdown_tx))),
            cancel_rx,
        };
        let srv_task = tokio::spawn(async move {
            run_attached_io(&mut srv_r, &mut srv_w, ctx).await;
        });

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(64);
        let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(64);
        let retired = Arc::new(AtomicBool::new(false));
        let cli_task = tokio::spawn(async move {
            pump_client_stream(cli_r, cli_w, cmd_rx, ctrl_rx, event_tx, retired).await;
        });

        // Send a 3-chunk paste + trailing Enter: chunk 0 fills the last 64 KiB
        // slot, chunk 1 hits MAX_PTY_WRITE_BYTES and latches rejection. Even if
        // the child reads 1 prefill chunk mid-flight, chunk 2 and trailing
        // Enter MUST NOT slip through out-of-order.
        let mut paste = vec![b'A'; MAX_DATA_CHUNK_BYTES];
        paste.extend(vec![b'B'; MAX_DATA_CHUNK_BYTES]);
        paste.extend(vec![b'C'; MAX_DATA_CHUNK_BYTES]);
        cmd_tx.send(SidecarCommand::Input(paste)).await.unwrap();
        cmd_tx
            .send(SidecarCommand::Input(b"\r".to_vec()))
            .await
            .unwrap();

        // Wait for the first visible refusal, then free one chunk (still non-empty!)
        // and send another Enter to confirm rejection stays latched until drained.
        let mut saw_rejection = false;
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(ev) = event_rx.recv().await {
                if matches!(ev, SidecarEvent::InputRejected(_)) {
                    saw_rejection = true;
                    break;
                }
            }
        })
        .await
        .expect("expected InputRejected");
        assert!(saw_rejection);

        // Drain ONE prefill chunk (leaving queue non-empty) and send trailing Enter.
        let (_ep, freed, _job) = write_rx.recv().await.unwrap();
        write_budget.jobs.fetch_sub(1, Ordering::AcqRel);
        write_budget.bytes.fetch_sub(freed, Ordering::AcqRel);
        cmd_tx
            .send(SidecarCommand::Input(b"\r".to_vec()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Drain everything that was admitted and prove neither 'B', 'C', nor '\r'
        // slipped in after rejection!
        let mut admitted = Vec::new();
        while let Ok((_ep, bytes, job)) = write_rx.try_recv() {
            write_budget.jobs.fetch_sub(1, Ordering::AcqRel);
            write_budget.bytes.fetch_sub(bytes, Ordering::AcqRel);
            if let PtyWriteJob::Input(data) = job {
                admitted.extend_from_slice(&data);
            }
        }
        assert!(
            !admitted.contains(&b'B') && !admitted.contains(&b'C') && !admitted.contains(&b'\r'),
            "rejected paste chunks or trailing Enter must never be admitted with a hole"
        );
        assert!(write_tx.is_empty());

        // Once completely drained, a fresh retry succeeds cleanly.
        cmd_tx
            .send(SidecarCommand::Input(b"RETRY_OK\n".to_vec()))
            .await
            .unwrap();
        let (_ep, bytes, job) = tokio::time::timeout(Duration::from_secs(3), write_rx.recv())
            .await
            .expect("retry after full drain should succeed")
            .unwrap();
        write_budget.jobs.fetch_sub(1, Ordering::AcqRel);
        write_budget.bytes.fetch_sub(bytes, Ordering::AcqRel);
        assert!(matches!(job, PtyWriteJob::Input(ref d) if d == b"RETRY_OK\n"));

        drop(ctrl_tx);
        drop(cmd_tx);
        srv_task.await.unwrap();
        cli_task.await.unwrap();
    }
}

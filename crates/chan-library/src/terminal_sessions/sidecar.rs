//! Platform-neutral sidecar PTY abstractions and restore types.
//!
//! Concrete IPC transport (Unix domain sockets / Windows `chan-winpipe`) and
//! the `chan __pty-shim` process runner live in `chan-server` so `chan-library`
//! stays dependency-light and `#![forbid(unsafe_code)]` with zero `Cargo.lock`
//! churn. Unit tests can supply an in-process [`SidecarLauncher`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
use std::sync::Arc;
use std::time::Duration;

use portable_pty::PtySize;
use serde::{Deserialize, Serialize};

use super::program_status::StoredProgramStatus;
use super::sidecar_proto::{HelloFrame, ShimExit};
use super::{ModeChange, OpenSequence, PaneSide, StoredPtySize, TRACKED_PRIVATE_MODES};

/// Platform-neutral terminal metadata checkpointed across restarts in
/// `sidecar-restart.json` and mirrored into each shim via `UpdateMeta`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParkedSessionMeta {
    pub tenant_prefix: String,
    pub session_id: String,
    pub tab_name: Option<String>,
    pub tab_group: Option<String>,
    #[serde(default)]
    pub spawn_name: Option<String>,
    #[serde(default)]
    pub spawn_group: Option<String>,
    pub window_id: Option<String>,
    pub pane_id: Option<String>,
    #[serde(default)]
    pub side: Option<PaneSide>,
    pub tab_id: Option<String>,
    pub cwd: Option<PathBuf>,
    pub command: Option<String>,
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub profile: Option<String>,
    pub mcp_env: bool,
    pub child_pid: Option<u32>,
    pub size: StoredPtySize,
    /// Raw PTY byte frontier consumed from the sidecar (`pty_seq`), strictly
    /// separate from [`Self::ring_seq`].
    #[serde(default)]
    pub pty_seq: u64,
    /// Displayed client ring frontier (`SessionOutput::ring.end_seq()`).
    pub ring_seq: u64,
    pub generation: u64,
    pub alt_screen: bool,
    pub private_modes: Vec<u16>,
    #[serde(default)]
    pub program_status: Option<StoredProgramStatus>,
    /// Bounded base64 tail of the displayed server ring (preserving banners
    /// and post-filter bytes behind `pty_seq` across restart).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub displayed_replay_b64: String,
    #[serde(default)]
    pub sealed: bool,
}

/// Persisted record for one live sidecar incarnation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SidecarSessionRecord {
    pub incarnation: String,
    pub endpoint: String,
    pub shim_pid: u32,
    pub shim_creation_time: u64,
    pub child_creation_time: u64,
    /// Monotonic commit timestamp (unix millis) used to break ties if two
    /// incarnations of the same `session_id` both survive an abrupt crash
    /// mid-replacement.
    #[serde(default)]
    pub committed_at_ms: u64,
    pub meta: ParkedSessionMeta,
}

/// Expected identity verified against `Hello` before sending `Attach` or `Close`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarExpectedIdentity {
    pub library_id: String,
    pub tenant_id: Option<String>,
    pub session_id: Option<String>,
    pub incarnation: Option<String>,
}

/// Request handed by `Session::spawn` to the injected [`SidecarLauncher`].
#[derive(Debug, Clone)]
pub struct SidecarSpawnRequest {
    pub tenant_id: String,
    pub session_id: String,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub size: PtySize,
    pub ring_bytes: usize,
    pub initial_meta_json: String,
}

/// Events streamed from the sidecar transport to `Session`'s reader loop.
#[derive(Debug, Clone)]
pub enum SidecarEvent {
    ReplayChunk {
        pty_seq_start: u64,
        bytes: Vec<u8>,
    },
    ReplayEnd {
        pty_seq_end: u64,
        lossy: bool,
        alt_screen: bool,
        private_modes: Vec<u16>,
        vt_tail: Vec<u8>,
    },
    Output {
        pty_seq_start: u64,
        bytes: Vec<u8>,
    },
    /// Emitted when the shim reader laps a slow controller during replay or
    /// live backpressure so the session mints a new generation and redraws.
    Lapped {
        pty_seq_end: u64,
        alt_screen: bool,
        private_modes: Vec<u16>,
        vt_tail: Vec<u8>,
    },
    PtyMeta {
        fg_pgrp: Option<u32>,
        echo: Option<bool>,
    },
    ResizeApplied(PtySize),
    ResizeError(String),
    InputRejected(String),
    Exit(ShimExit),
    Disconnected(String),
}

/// Data-plane commands sent from `Session` to the sidecar transport task.
#[derive(Debug)]
pub enum SidecarCommand {
    Input(Vec<u8>),
    InputSequence { parts: Vec<Vec<u8>>, gap: Duration },
    ProgramStatusReply(Vec<u8>),
    Resize(PtySize),
    Redraw,
}

/// Priority control-plane commands that bypass any queued data-plane input so
/// `Close`, `Detach`, and `UpdateMeta` never wait behind sustained typing or
/// paste bursts.
#[derive(Debug)]
pub enum SidecarControl {
    UpdateMeta(String),
    Detach(std::sync::mpsc::SyncSender<bool>),
    Close {
        grace_ms: u32,
        done: std::sync::mpsc::SyncSender<Option<ShimExit>>,
    },
}

/// Active sidecar handle returned by [`SidecarLauncher::spawn_and_attach`] or
/// [`SidecarLauncher::attach_existing`].
pub struct SidecarConnection {
    pub incarnation: String,
    pub endpoint: String,
    pub shim_pid: u32,
    pub shim_creation_time: u64,
    pub child_pid: Option<u32>,
    pub child_creation_time: u64,
    pub size: PtySize,
    pub initial_pty_seq: u64,
    pub initial_fg_pgrp: Option<u32>,
    pub initial_echo: Option<bool>,
    pub cmd_tx: tokio::sync::mpsc::Sender<SidecarCommand>,
    pub ctrl_tx: tokio::sync::mpsc::UnboundedSender<SidecarControl>,
    pub event_rx: tokio::sync::mpsc::Receiver<SidecarEvent>,
    /// Set to `true` once the shim process itself is confirmed retired.
    pub retired: Arc<AtomicBool>,
}

/// Snapshot of a live sidecar session's process identities and retirement
/// signal for bounded shutdown drain verification.
#[derive(Debug, Clone)]
pub(crate) struct SidecarProcessHandle {
    pub shim_pid: u32,
    pub shim_creation_time: u64,
    pub child_pid: Option<u32>,
    pub child_creation_time: u64,
    pub retired: Arc<AtomicBool>,
}

/// Sidecar runtime state attached to a live [`super::Session`].
#[derive(Debug)]
pub(super) struct SidecarSessionState {
    pub(super) tenant_prefix: String,
    pub(super) incarnation: String,
    pub(super) endpoint: String,
    pub(super) shim_pid: u32,
    pub(super) shim_creation_time: u64,
    pub(super) child_creation_time: u64,
    pub(super) committed_at_ms: u64,
    pub(super) pty_seq: AtomicU64,
    pub(super) cached_fg_pgrp: AtomicU32,
    pub(super) cached_echo: AtomicBool,
    pub(super) detached: AtomicBool,
    pub(super) retired: Arc<AtomicBool>,
    pub(super) ctrl_tx: tokio::sync::mpsc::UnboundedSender<SidecarControl>,
    pub(super) launcher: Arc<dyn SidecarLauncher>,
    /// Signalled once the reader thread has drained through the detach barrier
    /// so `detach_for_sidecar_restart` snapshots the exact post-detach output
    /// boundary before sealing.
    pub(super) reader_stopped: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

/// Injected launcher/parker hook implemented in `chan-server` (or in-process
/// for unit tests).
pub trait SidecarLauncher: Send + Sync + std::fmt::Debug + 'static {
    fn library_id(&self) -> &str;
    fn controller_epoch(&self) -> u64;
    fn spawn_and_attach(&self, req: SidecarSpawnRequest) -> anyhow::Result<SidecarConnection>;
    fn attach_existing(
        &self,
        endpoint: &str,
        expected: &SidecarExpectedIdentity,
        since_pty_seq: u64,
    ) -> anyhow::Result<(SidecarConnection, HelloFrame)>;
    /// Synchronously persist a newly committed (or replaced) session record so
    /// a durable winner exists before the caller retires the previous session.
    fn on_session_committed(&self, record: SidecarSessionRecord) -> anyhow::Result<()>;
    fn on_session_metadata_changed(&self, incarnation: &str);
    /// Retain `record` in the manifest while a closing/draining session awaits
    /// confirmed `Exit` and process retirement so a background manifest rewrite
    /// cannot erase lingering sidecars before teardown completes.
    fn on_session_closing(&self, _record: SidecarSessionRecord) {}
    fn on_session_closed(&self, incarnation: &str);
    /// Best-effort incarnation-pinned close invoked on explicit close or
    /// shutdown after an unexpected disconnect (when the controller pump is
    /// gone) and on failed spawn cleanup, never automatically on a transient
    /// disconnect.
    fn close_orphaned_endpoint(&self, endpoint: &str, incarnation: &str);
}

/// One live sidecar session queued for restore into a tenant during devserver
/// startup.
pub struct SidecarSessionImport {
    pub record: SidecarSessionRecord,
    pub connection: SidecarConnection,
    pub hello: HelloFrame,
    pub sealed_manifest: bool,
}

/// Classification of a skipped sidecar restore entry so callers never infer
/// permanency from free-form reason substrings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidecarSkipKind {
    /// Permanently unrecoverable (window deleted or closed, invalid identity,
    /// foreign library, host reboot, or duplicate live session ID): safe to
    /// prune a dangling standalone terminal window.
    Permanent,
    /// Transient or recoverable (session cap, registry draining, live tab
    /// name collision, unmounted tenant or runtime-dir mismatch, attach or
    /// replay error): keep the standalone window and manifest record intact
    /// for a later boot.
    Transient,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarSkippedSession {
    pub tenant_prefix: String,
    pub session_id: String,
    pub window_id: Option<String>,
    pub incarnation: String,
    pub kind: SidecarSkipKind,
    pub reason: String,
}

impl SidecarSkippedSession {
    pub fn from_record(
        record: &SidecarSessionRecord,
        kind: SidecarSkipKind,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            tenant_prefix: record.meta.tenant_prefix.clone(),
            session_id: record.meta.session_id.clone(),
            window_id: record.meta.window_id.clone(),
            incarnation: record.incarnation.clone(),
            kind,
            reason: reason.into(),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SidecarRestoreReport {
    pub restored: usize,
    pub skipped: Vec<String>,
    pub skipped_sessions: Vec<SidecarSkippedSession>,
}

impl SidecarRestoreReport {
    pub fn skip_record(
        &mut self,
        record: &SidecarSessionRecord,
        kind: SidecarSkipKind,
        reason: impl Into<String>,
    ) {
        let reason = reason.into();
        let session_id = if record.meta.session_id.is_empty() {
            "<missing>"
        } else {
            record.meta.session_id.as_str()
        };
        self.skipped.push(format!("session {session_id}: {reason}"));
        self.skipped_sessions
            .push(SidecarSkippedSession::from_record(record, kind, reason));
    }
}

/// Pure VT screen and tracked input-mode state machine shared between
/// `chan-library` and `chan-server::pty_shim` so detached ring wraps still
/// preserve alt-screen and DECSET modes (1, 9, 1000-1006, 1015, 1016, 2004).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VtModeTracker {
    alt_screen: bool,
    private_modes: BTreeSet<u16>,
    open: OpenSequence,
}

impl VtModeTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.open.step(byte, &mut |change| match change {
                ModeChange::Reset => {
                    self.alt_screen = false;
                    self.private_modes.clear();
                }
                ModeChange::Mode(mode, on) => {
                    if let Some(alt) = change.screen() {
                        self.alt_screen = alt;
                    }
                    if TRACKED_PRIVATE_MODES.contains(&mode) {
                        if on {
                            self.private_modes.insert(mode);
                        } else {
                            self.private_modes.remove(&mode);
                        }
                    }
                }
            });
        }
    }

    pub fn alt_screen(&self) -> bool {
        self.alt_screen
    }

    pub fn private_modes(&self) -> Vec<u16> {
        self.private_modes.iter().copied().collect()
    }

    pub fn pending_bytes(&self) -> Vec<u8> {
        self.open.pending_bytes()
    }

    pub fn reset_to(&mut self, alt_screen: bool, private_modes: &[u16], vt_tail: &[u8]) {
        self.alt_screen = alt_screen;
        self.private_modes = private_modes
            .iter()
            .copied()
            .filter(|mode| TRACKED_PRIVATE_MODES.contains(mode))
            .collect();
        self.open = OpenSequence::from_pending_bytes(vt_tail);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vt_mode_tracker_tracks_split_decset_alt_screen_and_reset() {
        let mut tracker = VtModeTracker::new();
        tracker.feed(b"\x1b[?1049h\x1b[?20");
        assert!(tracker.alt_screen());
        assert!(tracker.private_modes().is_empty());
        tracker.feed(b"04;1006h");
        assert_eq!(tracker.private_modes(), vec![1006, 2004]);
        tracker.feed(b"\x1b[?1049l");
        assert!(!tracker.alt_screen());
        assert_eq!(tracker.private_modes(), vec![1006, 2004]);
        tracker.feed(b"\x1bc");
        assert!(!tracker.alt_screen());
        assert!(tracker.private_modes().is_empty());
    }
}

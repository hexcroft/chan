//! Process-wide state for a mobile app, plus the connected-devserver
//! feed the embedded host merges into the launcher surface.
//!
//! One `Arc<AppState>` is built at boot over the shared config store and
//! handed to Tauri (`manage`), the embedded server, and every background
//! task; background runtime owners need the same handle Tauri commands
//! get, which is why the state is shared by `Arc` rather than owned by
//! the builder. The desktop's watcher, window-geometry, handoff, and
//! updater state has no mobile counterpart (single webview, OS-owned
//! lifecycle) and is not carried here.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use crate::config::{ConfigStore, DevserverRemoveHook, GatewayRemoveHook};
use crate::devserver::DevserverConns;
use crate::embedded::EmbeddedServer;
use crate::gateway::GatewayManager;

fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

/// Snapshot of the committed document generation and navigation epoch used to
/// fence user-initiated leaves without preempting active connections before
/// confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NavigationTicket {
    pub page_generation: u64,
    pub navigation_epoch: u64,
}

/// Admission rule for a `"main"` WebView navigation dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NavigationClaim {
    /// Proceed only while committed generation and navigation epoch still match.
    Exact(NavigationTicket),
    /// Unconditional security, auth, trust, or off-list eviction.
    Force,
}

/// Target transport identity for a remote page shown in `"main"`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PageTransportTarget {
    Gateway { gateway_id: String },
    Direct { devserver_id: String },
}

/// Transport baseline staged on a pending navigation and promoted into
/// `AppState::main_transport_state` only when replacement commits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PageTransportSeed {
    pub origin: String,
    pub target: PageTransportTarget,
    pub proxy_generation: u64,
    pub ingress_instance: Option<u64>,
}

/// Monotonic transport replacement state bound to the currently committed
/// remote document on `"main"`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PageTransportState {
    pub committed_gen: u64,
    pub navigation_epoch: u64,
    pub origin: String,
    pub target: PageTransportTarget,
    pub proxy_generation: u64,
    pub ingress_instance: Option<u64>,
    pub ready_replacement_generation: u64,
    pub acknowledged_generation: u64,
    pub latest_ready_sequence: Option<(u64, u64)>,
    pub js_listener_ready: bool,
    pub pending_ready_clear: bool,
}

/// WireGuard selection inputs staged before dispatch so the stamped
/// `dispatch_id` and promoted `committed_gen` bind stop guards to the exact
/// navigation that owns the selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StagedWireguardSelection {
    pub id: String,
    pub origin: String,
    pub generation: u64,
}

/// Staged metadata for one dispatched navigation of `"main"`, promoted into
/// `CommittedDocumentState` only when the WebView proves replacement.
#[derive(Default)]
pub(crate) struct StagedNavigationMeta {
    pub target_selected_wireguard: Option<StagedWireguardSelection>,
    pub target_last_remote_origin: Option<(String, String)>,
    pub target_computers_error_page: bool,
    pub target_transport_seed: Option<PageTransportSeed>,
    pub pending_show_card: Option<Option<String>>,
    pub prepared_commit: Option<crate::close_preflight::PreparedMobileCommit>,
    pub departure_tx: Option<tokio::sync::oneshot::Sender<bool>>,
}

/// Prepared close-preflight operation attached to a dispatched navigation so
/// post-commit navigation failure can restore a frozen or fenced outgoing page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingRecoveryOp {
    pub dispatch_id: u64,
    pub from_committed_gen: u64,
    pub operation_id: String,
    pub request_id: String,
    pub document_id: String,
}

/// Boot IPC event observed on Android between unproven `onPageStarted` and
/// proven commit (`onPageCommitVisible` / `onPageFinished`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BootIpcEvent {
    NativeVocabulary {
        preflight_protocol: Option<u32>,
    },
    ClosePreflightRegister {
        document_id: String,
        protocol_version: u32,
        recovery_listener_ready: bool,
        acknowledged_replacement_generation: Option<u64>,
    },
}

/// Boot IPC events buffered while an Android load has started but has not yet
/// proved replacement of the outgoing document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BufferedBootIpc {
    pub started_url: url::Url,
    pub load_seq: u64,
    /// Multiple unproven starts have the same callback URL.
    pub ambiguous_error: bool,
    pub events: Vec<BootIpcEvent>,
}

/// Lifecycle phase of an in-flight navigation dispatch before commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PendingNavPhase {
    Dispatched,
    AndroidStartedUnproven {
        load_seq: u64,
        started_url: url::Url,
    },
}

/// Transient per-dispatch navigation state staged until the WebView proves
/// document replacement.
pub(crate) struct PendingNavigationTicket {
    pub dispatch_id: u64,
    pub from_committed_gen: u64,
    pub target_url: url::Url,
    pub launcher_dispatch_marker: Option<String>,
    #[cfg(any(target_os = "ios", target_os = "android", test))]
    pub active_load_seq_at_dispatch: Option<u64>,
    pub target_selected_wireguard: Option<crate::wireguard::Selected>,
    pub target_last_remote_origin: Option<(String, String)>,
    pub target_computers_error_page: bool,
    pub target_transport_seed: Option<PageTransportSeed>,
    pub pending_show_card_written: bool,
    pub recovery_ops: Vec<PendingRecoveryOp>,
    pub departure_tx: Option<tokio::sync::oneshot::Sender<bool>>,
    pub left_listening_launcher: bool,
    pub phase: PendingNavPhase,
    pub target_revoked: bool,
    pub expired: bool,
}

/// Committed document state for `"main"`, mutated only at boot or on proven
/// replacement so uncommitted navigation failures leave the surviving page
/// intact.
pub(crate) struct CommittedDocumentState {
    pub committed_gen: u64,
    pub url: Option<url::Url>,
    pub selected_wireguard: Option<crate::wireguard::Selected>,
    pub last_remote_origin: Option<(String, String)>,
    pub computers_error_page: bool,
    pub document_support: crate::close_preflight::DocumentSupport,
    pub support_notify: Arc<tokio::sync::Notify>,
    pub launcher_listening: bool,
    pub last_committed_android_load_seq: Option<u64>,
    pub last_committed_dispatch_id: Option<u64>,
}

impl Default for CommittedDocumentState {
    fn default() -> Self {
        Self {
            committed_gen: 0,
            url: None,
            selected_wireguard: None,
            last_remote_origin: None,
            computers_error_page: false,
            document_support: crate::close_preflight::DocumentSupport::Unregistered,
            support_notify: Arc::new(tokio::sync::Notify::new()),
            launcher_listening: false,
            last_committed_android_load_seq: None,
            last_committed_dispatch_id: None,
        }
    }
}

const MAX_TRACKED_ANDROID_LOAD_FENCES: usize = 64;

/// Deferred reload state when iOS/macOS terminates `"main"`'s WebContent
/// process while suspended or while gateway transport recovery is still
/// running.
#[derive(Default)]
pub(crate) struct WebContentTerminationState {
    /// Committed document generation whose WebContent process died and still
    /// owes a reload once listeners and (for gateway pages) WireGuard ingress
    /// are ready.
    pub(crate) pending_gen: Option<u64>,
    /// Timestamp of the last automatic reload triggered for a terminated
    /// WebContent process, guarding against tight crash-reload loops.
    pub(crate) last_reload_at: Option<std::time::Instant>,
}

/// Active non-parking reload guard bound to the mounted document ticket and
/// foreground lifecycle generation so a superseded foreground resume cannot
/// strip reload protection from a newer editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NonParkingReloadState {
    pub id: u64,
    pub ticket: NavigationTicket,
    pub suspend_epoch: u64,
    pub fabric_ticket: Option<u64>,
}

/// Active `stop_webview_loading` attempt for an expiring dispatch so callbacks
/// arriving synchronously during the stop call can be discarded on stop proof
/// or reconciled when stop fails.
#[cfg(any(target_os = "ios", target_os = "android", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingStopAttempt {
    pub dispatch_id: u64,
    pub associated_seq: Option<u64>,
    pub observed_terminal_error: bool,
    pub observed_commit: Option<(u64, url::Url)>,
}

/// Unified navigation state protected by `AppState::navigation_lock`.
pub(crate) struct NavigationState {
    pub committed: CommittedDocumentState,
    pub pending: Option<PendingNavigationTicket>,
    /// Committed generation still owed eviction if a spared navigation fails.
    pub deferred_retirement: Option<u64>,
    pub android_active_load: Option<BufferedBootIpc>,
    pub fenced_android_load_seqs: VecDeque<u64>,
    pub errored_android_load_seqs: VecDeque<u64>,
    pub fenced_launcher_dispatch_markers: VecDeque<String>,
    #[cfg(any(target_os = "ios", target_os = "android", test))]
    pub stopping_dispatch: Option<PendingStopAttempt>,
    pub non_parking_reload: Option<NonParkingReloadState>,
    pub next_non_parking_reload_id: u64,
    pub navigation_epoch: u64,
    pub next_dispatch_id: u64,
    pub native_incarnation: u64,
}

impl NavigationState {
    /// Retirement clears the parked owner. Only a fresh approved dispatch
    /// restores ownership across a same-origin document replacement.
    pub(crate) fn matches_retired_page(&self, generation: u64, origin: &str) -> bool {
        self.committed.committed_gen == generation
            || (self.committed.last_remote_origin.is_none()
                && self
                    .committed
                    .url
                    .as_ref()
                    .and_then(crate::navigation::http_origin)
                    .as_deref()
                    == Some(origin))
    }

    /// A new dispatch can supersede this one without replacing the retired
    /// document. Keep the obligation on the mounted generation through both.
    pub(crate) fn defer_retirement_for_successor(&mut self) -> bool {
        if self.pending.as_ref().is_some_and(|p| !p.target_revoked) {
            self.deferred_retirement = Some(self.committed.committed_gen);
            true
        } else {
            false
        }
    }

    pub(crate) fn fence_android_load_seq(&mut self, seq: u64) {
        if seq == 0 || self.fenced_android_load_seqs.contains(&seq) {
            return;
        }
        if self.fenced_android_load_seqs.len() >= MAX_TRACKED_ANDROID_LOAD_FENCES {
            self.fenced_android_load_seqs.pop_front();
        }
        self.fenced_android_load_seqs.push_back(seq);
    }

    pub(crate) fn is_android_seq_fenced(&self, seq: u64) -> bool {
        self.fenced_android_load_seqs.contains(&seq)
    }

    pub(crate) fn record_errored_android_load_seq(&mut self, seq: u64) {
        if seq == 0 || self.errored_android_load_seqs.contains(&seq) {
            return;
        }
        if self.errored_android_load_seqs.len() >= MAX_TRACKED_ANDROID_LOAD_FENCES {
            self.errored_android_load_seqs.pop_front();
        }
        self.errored_android_load_seqs.push_back(seq);
    }

    pub(crate) fn is_android_seq_errored(&self, seq: u64) -> bool {
        self.errored_android_load_seqs.contains(&seq)
    }

    pub(crate) fn fence_launcher_dispatch_marker(&mut self, marker: String) {
        if marker.is_empty() || self.fenced_launcher_dispatch_markers.contains(&marker) {
            return;
        }
        if self.fenced_launcher_dispatch_markers.len() >= MAX_TRACKED_ANDROID_LOAD_FENCES {
            self.fenced_launcher_dispatch_markers.pop_front();
        }
        self.fenced_launcher_dispatch_markers.push_back(marker);
    }

    pub(crate) fn is_launcher_dispatch_marker_fenced(&self, marker: &str) -> bool {
        self.fenced_launcher_dispatch_markers
            .iter()
            .any(|existing| existing == marker)
    }
}

impl Default for NavigationState {
    fn default() -> Self {
        Self {
            committed: CommittedDocumentState::default(),
            pending: None,
            deferred_retirement: None,
            android_active_load: None,
            fenced_android_load_seqs: VecDeque::new(),
            errored_android_load_seqs: VecDeque::new(),
            fenced_launcher_dispatch_markers: VecDeque::new(),
            #[cfg(any(target_os = "ios", target_os = "android", test))]
            stopping_dispatch: None,
            non_parking_reload: None,
            next_non_parking_reload_id: 0,
            navigation_epoch: 0,
            next_dispatch_id: 0,
            native_incarnation: 1,
        }
    }
}

/// Reconnect hook for a rostered row whose registration moved proxy
/// nodes: fires the normal connect flow for one synthesized row id.
/// The roster poll cannot see the concrete `AppHandle`, so mobile boot
/// fills this cell once Tauri setup runs.
pub type DevserverReconnectHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Rejected-token hook for a direct devserver: its workspace poll fires it
/// with the row id and the message when the devserver refuses the phone's
/// token. The poll cannot see the concrete `AppHandle`, so mobile boot fills
/// this cell once Tauri setup runs.
pub type DevserverTokenRejectedHook = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Process-wide state. Shared via `Arc` because Tauri commands and
/// background runtime owners need the same state handle.
pub struct AppState {
    pub(crate) platform: OnceLock<Arc<dyn crate::MobilePlatform>>,
    /// Unified committed and pending navigation state for `"main"`.
    ///
    /// Lock order: `pending_notices -> navigation_lock -> { close_preflight,
    /// pending_show_card }` and `recovery_event_lock -> { navigation_lock ->
    /// { close_preflight, pending_show_card }, main_transport_state }`. Never
    /// held across `.await`, `window.navigate`, `window.eval`, or native
    /// dialogs.
    pub(crate) navigation_lock: Mutex<NavigationState>,
    /// Active close-preflight and finalize waiter registry for `"main"`.
    pub(crate) close_preflight: crate::close_preflight::ClosePreflightState,
    /// In-flight `request_close_window` departure and post-departure discard
    /// marker used to coalesce server-pushed `window_discarded` echoes.
    pub(crate) active_close_window: Mutex<Option<crate::close_preflight::ActiveCloseWindow>>,
    /// Single-flight state machine for native platform Back / swipe gestures.
    pub(crate) back_request: Mutex<crate::close_preflight::BackRequestState>,
    /// Monotonic transport replacement tracking for the currently committed
    /// remote document, acquired under `recovery_event_lock -> main_transport_state`.
    pub(crate) main_transport_state: Mutex<Option<PageTransportState>>,
    /// Last reported server version string per remote devserver origin, used
    /// strictly as a boot-evidence wait hint.
    pub(crate) remote_origin_versions: Mutex<HashMap<String, String>>,
    /// Shared config handle. An `Arc<Mutex<...>>` (not a bare `Mutex`)
    /// so the launcher's config registries, installed into the embedded
    /// host, write the SAME config the app's own commands read: every
    /// full-file rewrite serializes through one lock, so a devserver
    /// CRUD cannot lose an update to a concurrent save.
    pub store: Arc<Mutex<ConfigStore>>,
    /// In-process chan-server host for local workspaces. Initialized
    /// during Tauri setup, after the async runtime is available for
    /// Tokio listener registration.
    pub embedded: OnceLock<EmbeddedServer>,
    /// Live connections to devservers, keyed by `Devserver.id`. A
    /// devserver present here is connected (the launcher polls its
    /// workspace list and can open its tenants); absent means
    /// disconnected. In memory only: the bearer token rotates, so it
    /// is re-acquired on each connect.
    pub devservers: Arc<DevserverConns>,
    /// The launcher's connected-devserver feed source. Installed on
    /// the embedded host; populated on connect and drained on
    /// disconnect. The host reads it when assembling the launcher's
    /// window + workspace lists.
    pub devserver_feed: Arc<DevserverFeed>,
    /// Devservers with a connect request currently in flight. A second
    /// connect coalesces into the first instead of spawning another
    /// control terminal.
    pub devserver_connecting: Arc<Mutex<HashSet<String>>>,
    /// One cancel handle per live connect. Kept separately from the feed
    /// token because a connection is registered only when its connect ends.
    devserver_attempts: Mutex<HashMap<String, Arc<tokio_util::sync::CancellationToken>>>,
    /// Current scripted control run per devserver. The generation
    /// binds the prefix and connect result so a stale run cannot emit
    /// against or overwrite a newer connect attempt.
    pub control_terminal_runs: Mutex<HashMap<String, ControlTerminalRun>>,
    /// Devservers whose control script exited (or whose connect
    /// failed) while the control terminal is still live: the
    /// connection is marked down but the control terminal is KEPT at
    /// "process exited" so the user can read the death reason.
    /// Reconnect is BLOCKED for these ids until the control terminal
    /// is closed, so the user has to see why it ended (or hit
    /// Reconnect, whose teardown reaps it).
    pub control_terminal_dead: Mutex<HashSet<String>>,
    /// Per synthesized row serialization for connect, trust mutation,
    /// roster revocation, and gateway cascades. Holding the async
    /// lock makes DELETE wait for an older connect to settle and then
    /// tear it down, while a connect that starts later observes the
    /// revoked policy before any entry or capability work.
    native_policy_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// WebKit writes can finish after their caller times out. Exact-origin
    /// serialization survives replacement of the native connection.
    native_cookie_writers: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Monotonic policy generation per synthesized row. Connect
    /// captures it before entry work and rechecks it immediately
    /// before registration; trust revocation, roster invalidation and
    /// Abandon bump it.
    native_policy_generations: Mutex<HashMap<String, u64>>,
    /// Orders short final writes against policy invalidation without holding
    /// the generation map while callbacks inspect WireGuard access.
    native_policy_commit: Mutex<()>,
    /// Disconnect hook fired when a row goes away: by the launcher's
    /// `DevserverConfigRegistry` after an HTTP
    /// `DELETE /api/library/devservers/{id}`, and by the roster poll for a
    /// row that is removed, moves proxy nodes or loses trust. It runs
    /// `disconnect_devserver`, which stops a connect in flight and reaps a
    /// live connection. The registry (chan-server
    /// side) cannot see the `AppHandle`, so it is installed with this
    /// shared cell and the boot fills it (with a closure over the
    /// `AppHandle`) once Tauri setup runs.
    pub devserver_remove_hook: Arc<OnceLock<DevserverRemoveHook>>,
    /// The reconnect analogue of `devserver_remove_hook`: the roster
    /// poll detects a rostered row's registration moving proxy nodes
    /// but cannot see the concrete `AppHandle` the connect path
    /// needs, so it fires this cell after tearing the old connection
    /// down. Filled once Tauri setup runs.
    pub devserver_reconnect_hook: Arc<OnceLock<DevserverReconnectHook>>,
    /// Fired by a direct devserver's workspace poll when the devserver
    /// rejects the phone's token, as it does once the token rotates: the
    /// boot's closure tells the person and disconnects the row. Filled once
    /// Tauri setup runs.
    pub devserver_token_rejected_hook: Arc<OnceLock<DevserverTokenRejectedHook>>,
    /// The gateway analogue of `devserver_remove_hook`: HTTP
    /// `DELETE /api/library/gateways/{id}` drops a row, so that path
    /// runs the same cascade teardown the Tauri command does. Filled
    /// once Tauri setup runs.
    pub gateway_remove_hook: Arc<OnceLock<GatewayRemoveHook>>,
    /// The managed per-gateway runtime map: connect state, roster
    /// cache, poll handles. Shared with the config registry (its
    /// live-state projection) and every gateway operation.
    pub gateway_manager: Arc<GatewayManager>,
    /// Windows hidden ("buried") by a hide gesture, in bury order
    /// (most recent last). On mobile the single webview is never buried;
    /// the list exists so the window-ops label resolution and the
    /// last-shown guard read the same state as on desktop.
    pub buried_windows: Mutex<Vec<BuriedWindow>>,
    /// Native labels whose next `CloseRequested` is an explicit
    /// launcher or `cs window hide` gesture. The close handler
    /// consumes the one-shot flag and buries directly instead of
    /// showing the confirmation.
    pub silent_hides: Mutex<HashSet<String>>,
    /// The terminal background opacity the windows were last told, so
    /// the config hook's call for the app's own write (already
    /// announced by the command that wrote it) sends nothing again.
    /// `None` until the first announcement; a window reads its first
    /// value through the command.
    pub terminal_background_opacity: Mutex<Option<u32>>,
    /// Pending `show_computers_for_window` card id to emit once `"main"`
    /// finishes loading the loopback launcher.
    pub(crate) pending_show_card: Mutex<Option<Option<String>>>,
    /// Launcher notices raised while no launcher page listened for them:
    /// emitted once the next launcher page on `"main"` proves its listener,
    /// at most one per source and the newest [`crate::PENDING_NOTICES_MAX`].
    pub(crate) pending_notices: Mutex<Vec<crate::gateway::LauncherNotice>>,
    /// The generations the launcher's delivery script was evaluated with, in
    /// order, for tests to drive the delivery the page would make.
    #[cfg(test)]
    pub(crate) delivery_evals: Mutex<Vec<u64>>,
    /// How often a test checks a navigation that left the launcher for a
    /// failure before it committed; none keeps the watch off.
    #[cfg(test)]
    pub(crate) uncommitted_check_every_for_test: Mutex<Option<std::time::Duration>>,
    /// Simulate a synchronous WebView URL read blocked on the UI thread.
    #[cfg(test)]
    pub(crate) uncommitted_url_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Override for the 150 s uncommitted departure bound in tests.
    #[cfg(test)]
    pub(crate) uncommitted_bound_for_test: Mutex<Option<std::time::Duration>>,
    /// When true in tests, `navigate_main_on_ui_thread` keeps the navigation
    /// in `PendingNavigationTicket` instead of committing immediately in
    /// `MockRuntime`.
    #[cfg(test)]
    pub(crate) defer_mock_commit: std::sync::atomic::AtomicBool,
    /// Signaled whenever a navigation stages a `PendingNavigationTicket` in
    /// tests so async harnesses can synchronize without sleeps.
    #[cfg(test)]
    pub(crate) pending_dispatch_notify: tokio::sync::Notify,
    /// Receives every recovery state, emitted or held back, for tests that
    /// read the workers' progress whatever page `"main"` shows.
    #[cfg(test)]
    pub(crate) recovery_event_tap:
        Mutex<Option<tokio::sync::mpsc::UnboundedSender<serde_json::Value>>>,
    /// The `cs tunnel` listeners open on the phone's loopback.
    pub(crate) tunnels: crate::revtunnel::Tunnels,
    /// Immediate wake signal for connected rostered-devserver poll loops on
    /// foreground resume, so workspace, window, and tmux caches refresh as
    /// soon as mobile polling unpauses instead of waiting out the poll timer.
    pub(crate) devserver_poll_resync: tokio::sync::Notify,
    #[cfg(test)]
    pub(crate) devserver_poll_processed: tokio::sync::Notify,
    #[cfg(test)]
    pub(crate) feed_connect_starts: Mutex<Vec<tokio::time::Instant>>,
    /// When each window-feed attempt ended, so a test can time the reconnect
    /// delay on its own, apart from how long an attempt's real I/O took.
    #[cfg(test)]
    pub(crate) feed_connect_ends: Mutex<Vec<tokio::time::Instant>>,
    #[cfg(test)]
    pub(crate) resume_error: Mutex<Option<String>>,
    /// One retry worker per gateway and foreground generation.
    pub(crate) recovery_jobs: Mutex<HashMap<String, crate::mobile_auth::RecoveryJob>>,
    pub(crate) next_recovery_job_id: AtomicU64,
    pub(crate) recovery_now:
        Mutex<HashMap<crate::mobile_auth::RecoveryScope, crate::mobile_auth::RecoveryInvocation>>,
    pub(crate) next_recovery_invocation_id: AtomicU64,
    /// Last native reload target and time; another page can reload immediately.
    pub(crate) last_reload: Mutex<Option<(url::Url, std::time::Instant)>>,
    /// Deferred reload state when iOS/macOS terminates `"main"`'s WebContent
    /// process while suspended or mid-recovery.
    pub(crate) web_content_termination: Mutex<WebContentTerminationState>,
    pub(crate) listener_recovery: Mutex<Option<(u64, tokio_util::sync::CancellationToken)>>,
    pub(crate) listener_recovery_lock: tokio::sync::Mutex<()>,
    /// Proxy and embedded restart throttles are independent.
    pub(crate) last_listener_restart:
        Mutex<(Option<std::time::Instant>, Option<std::time::Instant>)>,
    pub(crate) listeners_proved: std::sync::atomic::AtomicBool,
    pub(crate) listener_proof_epoch: Mutex<u64>,
    /// Lifecycle generation for suspend/resume fencing: even in foreground,
    /// odd while suspended.
    pub(crate) suspend_epoch: AtomicU64,
    /// The foreground notification already handling this suspended generation.
    pub(crate) foreground_resume_epoch: Mutex<Option<u64>>,
    /// Foreground epoch and number of sweeps still registering gateway jobs.
    pub(crate) gateway_registration: Mutex<Option<(u64, usize)>>,
    pub(crate) mobile_suspended: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(crate) listener_probe_started: tokio::sync::Notify,
    pub(crate) proxy_timeouts: Mutex<crate::mobile_auth::ProxyTimeoutTracker>,
    pub(crate) recovery_event_sequence: std::sync::atomic::AtomicU64,
    pub(crate) recovery_event_lock: Mutex<()>,
    #[cfg(test)]
    pub(crate) recovery_runs: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(crate) recovery_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// Barriers held inside `start_wireguard_recovery_scoped` before touching
    /// `recovery_jobs`, keyed by target origin (`None` for `All` sweeps).
    #[cfg(test)]
    pub(crate) pre_registration_barriers: Mutex<HashMap<Option<String>, TestBarrier>>,
    /// Barriers held inside `mobile_recover_connection` after foreground resume
    /// completes and before awaiting the started worker's first attempt.
    #[cfg(test)]
    pub(crate) pre_wait_barriers: Mutex<HashMap<String, TestBarrier>>,
    /// Barriers held inside `recover_gateway` after its unlocked stale check
    /// and before calling `emit_recovery_state`, keyed by `job_id`.
    #[cfg(test)]
    pub(crate) pre_publication_barriers: Mutex<HashMap<u64, TestBarrier>>,
    /// Barriers held inside `emit_recovery_state` after reading `window.url()`
    /// and before acquiring `recovery_event_lock`, keyed by gateway id,
    /// `"listeners"`, or `"current-page"`.
    #[cfg(test)]
    pub(crate) event_lookup_barriers: Mutex<HashMap<String, TestBarrier>>,
    #[cfg(test)]
    pub(crate) reconnect_timeout_for_test: Mutex<Option<std::time::Duration>>,
    #[cfg(test)]
    pub(crate) navigate_guarded_timeout_for_test: Mutex<Option<std::time::Duration>>,
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(crate) main_thread_dispatch_hook: Mutex<
        Option<Arc<dyn Fn(Box<dyn FnOnce() + Send + 'static>) -> Result<(), String> + Send + Sync>>,
    >,
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(crate) after_ui_running_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    pub(crate) connect_before_commit:
        Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    /// Lets a direct connect reach a plain-http devserver on this machine, the
    /// only devserver a host test can serve; every other refusal still holds.
    #[cfg(test)]
    pub(crate) admit_loopback_direct_for_test: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(crate) connect_after_commit:
        Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    #[cfg(test)]
    pub(crate) teardown_observed_urls:
        Mutex<Option<tokio::sync::mpsc::UnboundedSender<Option<url::Url>>>>,
    /// The teardown the last Abandon spawned, for a test to await.
    #[cfg(test)]
    pub(crate) abandon_teardown:
        Mutex<Option<tauri::async_runtime::JoinHandle<tauri::Result<String>>>>,
    /// Per-devserver cancellation token stopping its window feed and workspace
    /// poll tasks on disconnect or replacement.
    devserver_cancels: Mutex<HashMap<String, tokio_util::sync::CancellationToken>>,
}

impl AppState {
    /// Fresh process state over a config store: every runtime map
    /// empty, every cell unfilled. The single construction path,
    /// shared by the real app and by tests driving the gateway and
    /// devserver flows.
    pub(crate) fn with_store(store: Arc<Mutex<ConfigStore>>) -> Self {
        Self {
            platform: OnceLock::new(),
            navigation_lock: Mutex::new(NavigationState::default()),
            close_preflight: crate::close_preflight::ClosePreflightState::default(),
            active_close_window: Mutex::new(None),
            back_request: Mutex::new(crate::close_preflight::BackRequestState::default()),
            main_transport_state: Mutex::new(None),
            remote_origin_versions: Mutex::new(HashMap::new()),
            store,
            embedded: OnceLock::new(),
            devservers: Arc::new(DevserverConns::default()),
            devserver_feed: Arc::new(DevserverFeed::default()),
            devserver_connecting: Arc::new(Mutex::new(HashSet::new())),
            devserver_attempts: Mutex::new(HashMap::new()),
            control_terminal_runs: Mutex::new(HashMap::new()),
            control_terminal_dead: Mutex::new(HashSet::new()),
            native_policy_locks: Mutex::new(HashMap::new()),
            native_cookie_writers: Mutex::new(HashMap::new()),
            native_policy_generations: Mutex::new(HashMap::new()),
            native_policy_commit: Mutex::new(()),
            devserver_remove_hook: Arc::new(OnceLock::new()),
            devserver_reconnect_hook: Arc::new(OnceLock::new()),
            devserver_token_rejected_hook: Arc::new(OnceLock::new()),
            gateway_remove_hook: Arc::new(OnceLock::new()),
            gateway_manager: Arc::new(GatewayManager::default()),
            buried_windows: Mutex::new(Vec::new()),
            silent_hides: Mutex::new(HashSet::new()),
            terminal_background_opacity: Mutex::new(None),
            pending_show_card: Mutex::new(None),
            pending_notices: Mutex::new(Vec::new()),
            #[cfg(test)]
            delivery_evals: Mutex::new(Vec::new()),
            #[cfg(test)]
            uncommitted_check_every_for_test: Mutex::new(None),
            #[cfg(test)]
            uncommitted_url_hook: Mutex::new(None),
            #[cfg(test)]
            uncommitted_bound_for_test: Mutex::new(None),
            #[cfg(test)]
            defer_mock_commit: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            pending_dispatch_notify: tokio::sync::Notify::new(),
            #[cfg(test)]
            recovery_event_tap: Mutex::new(None),
            tunnels: Default::default(),
            devserver_poll_resync: tokio::sync::Notify::new(),
            #[cfg(test)]
            devserver_poll_processed: tokio::sync::Notify::new(),
            #[cfg(test)]
            feed_connect_starts: Mutex::new(Vec::new()),
            #[cfg(test)]
            feed_connect_ends: Mutex::new(Vec::new()),
            #[cfg(test)]
            resume_error: Mutex::new(None),
            recovery_jobs: Mutex::new(HashMap::new()),
            next_recovery_job_id: AtomicU64::new(1),
            recovery_now: Mutex::new(HashMap::new()),
            next_recovery_invocation_id: AtomicU64::new(1),
            last_reload: Mutex::new(None),
            web_content_termination: Mutex::new(WebContentTerminationState::default()),
            listener_recovery: Mutex::new(None),
            listener_recovery_lock: tokio::sync::Mutex::new(()),
            last_listener_restart: Mutex::new((None, None)),
            listeners_proved: std::sync::atomic::AtomicBool::new(false),
            listener_proof_epoch: Mutex::new(0),
            suspend_epoch: AtomicU64::new(0),
            foreground_resume_epoch: Mutex::new(None),
            gateway_registration: Mutex::new(None),
            mobile_suspended: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            listener_probe_started: tokio::sync::Notify::new(),
            proxy_timeouts: Mutex::new(crate::mobile_auth::ProxyTimeoutTracker::default()),
            recovery_event_sequence: std::sync::atomic::AtomicU64::new(0),
            recovery_event_lock: Mutex::new(()),
            #[cfg(test)]
            recovery_runs: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            recovery_gate: Mutex::new(None),
            #[cfg(test)]
            pre_registration_barriers: Mutex::new(HashMap::new()),
            #[cfg(test)]
            pre_wait_barriers: Mutex::new(HashMap::new()),
            #[cfg(test)]
            pre_publication_barriers: Mutex::new(HashMap::new()),
            #[cfg(test)]
            event_lookup_barriers: Mutex::new(HashMap::new()),
            #[cfg(test)]
            reconnect_timeout_for_test: Mutex::new(None),
            #[cfg(test)]
            navigate_guarded_timeout_for_test: Mutex::new(None),
            #[cfg(test)]
            main_thread_dispatch_hook: Mutex::new(None),
            #[cfg(test)]
            after_ui_running_hook: Mutex::new(None),
            #[cfg(test)]
            connect_before_commit: Mutex::new(None),
            #[cfg(test)]
            admit_loopback_direct_for_test: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            connect_after_commit: Mutex::new(None),
            #[cfg(test)]
            teardown_observed_urls: Mutex::new(None),
            #[cfg(test)]
            abandon_teardown: Mutex::new(None),
            devserver_cancels: Mutex::new(HashMap::new()),
        }
    }

    /// Snapshot the committed document URL of `"main"`.
    pub(crate) fn committed_url(&self) -> Option<url::Url> {
        lock_or_recover(&self.navigation_lock).committed.url.clone()
    }

    /// Current committed document generation of `"main"`.
    pub(crate) fn committed_gen(&self) -> u64 {
        lock_or_recover(&self.navigation_lock)
            .committed
            .committed_gen
    }

    /// Current monotonic navigation epoch of `"main"`.
    pub(crate) fn navigation_epoch(&self) -> u64 {
        lock_or_recover(&self.navigation_lock).navigation_epoch
    }

    /// Current native WebView incarnation of `"main"`.
    pub(crate) fn native_incarnation(&self) -> u64 {
        lock_or_recover(&self.navigation_lock).native_incarnation
    }

    /// Capture `(committed_gen, navigation_epoch)` without bumping either
    /// counter so cancelling preflight preserves active WireGuard stop guards.
    pub(crate) fn capture_navigation_ticket(&self) -> NavigationTicket {
        let nav = lock_or_recover(&self.navigation_lock);
        NavigationTicket {
            page_generation: nav.committed.committed_gen,
            navigation_epoch: nav.navigation_epoch,
        }
    }

    /// Atomically snapshot `(committed.url, NavigationTicket)` under a single
    /// `navigation_lock` acquisition before slow async fetches or preflight.
    pub(crate) fn capture_committed_url_and_ticket(&self) -> (Option<url::Url>, NavigationTicket) {
        let nav = lock_or_recover(&self.navigation_lock);
        (
            nav.committed.url.clone(),
            NavigationTicket {
                page_generation: nav.committed.committed_gen,
                navigation_epoch: nav.navigation_epoch,
            },
        )
    }

    /// Whether `(committed_gen, navigation_epoch)` still match `ticket`.
    pub(crate) fn navigation_ticket_matches(&self, ticket: NavigationTicket) -> bool {
        let nav = lock_or_recover(&self.navigation_lock);
        nav.committed.committed_gen == ticket.page_generation
            && nav.navigation_epoch == ticket.navigation_epoch
    }

    /// The cache can be revoked before the listener proof is withdrawn.
    pub(crate) fn webview_transport_ready(&self) -> bool {
        self.listeners_proved
            .load(std::sync::atomic::Ordering::SeqCst)
            && self.proxy_cache_ready_for_reload()
    }

    fn proxy_cache_ready_for_reload(&self) -> bool {
        !self.platform.get().is_some_and(|p| p.needs_proxy_cache())
            || self.gateway_manager.fabric.get().is_some_and(|fabric| {
                fabric
                    .cache_ready
                    .load(std::sync::atomic::Ordering::Acquire)
            })
    }

    /// Arm non-parking listener recovery for the currently mounted page and
    /// foreground lifecycle generation so retries and joined recovery runs keep
    /// an unfrozen editor mounted until a new navigation, matching foreground
    /// operation, or successful listener proof supersedes it.
    pub(crate) fn arm_non_parking_reload(
        &self,
        ticket: NavigationTicket,
        suspend_epoch: u64,
        fabric_ticket: Option<u64>,
    ) -> bool {
        let mut nav = lock_or_recover(&self.navigation_lock);
        if self
            .mobile_suspended
            .load(std::sync::atomic::Ordering::Acquire)
            || self
                .suspend_epoch
                .load(std::sync::atomic::Ordering::Acquire)
                != suspend_epoch
            || self
                .gateway_manager
                .fabric
                .get()
                .map(|fabric| fabric.resume_ticket())
                != fabric_ticket
            || !self.proxy_cache_ready_for_reload()
        {
            return false;
        }
        if nav.committed.committed_gen == ticket.page_generation
            && nav.navigation_epoch == ticket.navigation_epoch
        {
            nav.next_non_parking_reload_id = nav.next_non_parking_reload_id.saturating_add(1);
            let id = nav.next_non_parking_reload_id;
            nav.non_parking_reload = Some(NonParkingReloadState {
                id,
                ticket,
                suspend_epoch,
                fabric_ticket,
            });
            true
        } else {
            false
        }
    }

    /// Snapshot the latest monotonic non-parking reload guard identifier.
    pub(crate) fn current_non_parking_reload_id(&self) -> u64 {
        lock_or_recover(&self.navigation_lock).next_non_parking_reload_id
    }

    /// Clear any active reload non-parking mode unconditionally.
    pub(crate) fn clear_non_parking_reload(&self) {
        lock_or_recover(&self.navigation_lock).non_parking_reload = None;
    }

    /// Atomically clear `non_parking_reload` only when it belongs to an older
    /// or matching foreground operation, preserving protection armed by a newer
    /// reload or newer foreground generation.
    pub(crate) fn clear_non_parking_reload_for_operation(
        &self,
        expected_suspend_epoch: u64,
        expected_fabric_ticket: Option<u64>,
        max_reload_id: Option<u64>,
        expected_nav_ticket: Option<NavigationTicket>,
    ) {
        let mut nav = lock_or_recover(&self.navigation_lock);
        let Some(guard) = nav.non_parking_reload else {
            return;
        };
        let current_suspend_epoch = self
            .suspend_epoch
            .load(std::sync::atomic::Ordering::Acquire);
        let current_fabric_ticket = self
            .gateway_manager
            .fabric
            .get()
            .map(|fabric| fabric.resume_ticket());
        let guard_is_stale = guard.ticket.page_generation != nav.committed.committed_gen
            || guard.ticket.navigation_epoch != nav.navigation_epoch
            || guard.suspend_epoch != current_suspend_epoch
            || guard.fabric_ticket != current_fabric_ticket;
        let matches_operation = guard.suspend_epoch == expected_suspend_epoch
            && guard.fabric_ticket == expected_fabric_ticket
            && max_reload_id.is_none_or(|max_id| guard.id <= max_id)
            && expected_nav_ticket.is_none_or(|ticket| guard.ticket == ticket);
        if guard_is_stale || matches_operation {
            nav.non_parking_reload = None;
        }
    }

    /// Whether a reload non-parking guard still matches the currently
    /// committed page generation, navigation epoch, and foreground lifecycle.
    pub(crate) fn is_non_parking_reload_active(&self) -> bool {
        let nav = lock_or_recover(&self.navigation_lock);
        nav.non_parking_reload.is_some_and(|guard| {
            guard.ticket.page_generation == nav.committed.committed_gen
                && guard.ticket.navigation_epoch == nav.navigation_epoch
                && !self
                    .mobile_suspended
                    .load(std::sync::atomic::Ordering::Acquire)
                && self
                    .suspend_epoch
                    .load(std::sync::atomic::Ordering::Acquire)
                    == guard.suspend_epoch
                && self
                    .gateway_manager
                    .fabric
                    .get()
                    .map(|fabric| fabric.resume_ticket())
                    == guard.fabric_ticket
                && self.proxy_cache_ready_for_reload()
        })
    }

    /// Claim `navigation_epoch` ahead of an async leave only while
    /// `(committed_gen, navigation_epoch)` still match `expected`, retiring
    /// report waiters without disturbing active finalize operations.
    pub(crate) fn claim_async_leave_ticket_for(
        &self,
        expected: NavigationTicket,
    ) -> Result<NavigationTicket, String> {
        let mut nav = lock_or_recover(&self.navigation_lock);
        if nav.committed.committed_gen != expected.page_generation
            || nav.navigation_epoch != expected.navigation_epoch
        {
            return Err("navigation was superseded".to_string());
        }
        nav.navigation_epoch = nav.navigation_epoch.saturating_add(1);
        nav.non_parking_reload = None;
        self.close_preflight.retire_reports_only();
        Ok(NavigationTicket {
            page_generation: nav.committed.committed_gen,
            navigation_epoch: nav.navigation_epoch,
        })
    }

    /// Claim `navigation_epoch` ahead of an async leave and retire active
    /// report waiters so superseded reconnects cannot land.
    #[cfg(test)]
    pub(crate) fn claim_async_leave_ticket(&self) -> NavigationTicket {
        let mut nav = lock_or_recover(&self.navigation_lock);
        nav.navigation_epoch = nav.navigation_epoch.saturating_add(1);
        nav.non_parking_reload = None;
        self.close_preflight.retire_reports_only();
        NavigationTicket {
            page_generation: nav.committed.committed_gen,
            navigation_epoch: nav.navigation_epoch,
        }
    }

    /// Whether the committed page on `"main"` is a launcher that proved its
    /// notice listener and has no navigation pending.
    pub(crate) fn launcher_is_listening(&self) -> bool {
        let nav = lock_or_recover(&self.navigation_lock);
        nav.committed.launcher_listening && nav.pending.is_none()
    }

    /// Mark the committed launcher page as listening if `generation` still
    /// matches `committed_gen` and no navigation is pending.
    pub(crate) fn mark_launcher_listening(&self, generation: u64) -> bool {
        let mut nav = lock_or_recover(&self.navigation_lock);
        if nav.committed.committed_gen == generation && nav.pending.is_none() {
            nav.committed.launcher_listening = true;
            true
        } else {
            false
        }
    }

    /// Snapshot the committed WireGuard selection, if any.
    pub(crate) fn selected_wireguard_snapshot(&self) -> Option<crate::wireguard::Selected> {
        lock_or_recover(&self.navigation_lock)
            .committed
            .selected_wireguard
            .clone()
    }

    /// Whether either the committed page or a pending navigation targets a
    /// WireGuard selection for `id`.
    pub(crate) fn has_selected_wireguard_for(&self, id: &str) -> bool {
        let nav = lock_or_recover(&self.navigation_lock);
        nav.committed
            .selected_wireguard
            .as_ref()
            .is_some_and(|selected| selected.id == id)
            || nav
                .pending
                .as_ref()
                .and_then(|pending| pending.target_selected_wireguard.as_ref())
                .is_some_and(|selected| selected.id == id)
    }

    /// Remove and return all WireGuard selections matching `id` across pending
    /// and committed state so `wireguard::stop_selected` can stop both
    /// in-flight navigations and a surviving committed page if a pending reload
    /// rolls back before the queued stop runs.
    ///
    /// Also revokes any matching pending navigation and clears matching
    /// committed `last_remote_origin` so a same-origin reload or organic commit
    /// arriving before `stop_selected` executes on the UI thread is rejected as
    /// off-list rather than kept via the parked-origin reconnect exception.
    pub(crate) fn take_selected_wireguard_for(
        &self,
        id: &str,
    ) -> Option<crate::wireguard::TakenWireguardSelections> {
        let mut nav = lock_or_recover(&self.navigation_lock);
        let pending_match = nav.pending.as_mut().and_then(|pending| {
            if pending
                .target_selected_wireguard
                .as_ref()
                .is_some_and(|selected| selected.id == id)
            {
                pending.target_last_remote_origin = None;
                pending.target_revoked = true;
                pending.target_selected_wireguard.take()
            } else {
                None
            }
        });
        let committed_match = if nav
            .committed
            .selected_wireguard
            .as_ref()
            .is_some_and(|selected| selected.id == id)
        {
            nav.committed.selected_wireguard.take()
        } else {
            None
        };
        if pending_match.is_none() && committed_match.is_none() {
            return None;
        }
        for selected in pending_match.iter().chain(committed_match.iter()) {
            let revoked_origin = selected.origin().to_string();
            if let Some(pending) = nav.pending.as_mut() {
                let targets_revoked = crate::navigation::http_origin(&pending.target_url)
                    .as_deref()
                    == Some(revoked_origin.as_str())
                    || pending
                        .target_last_remote_origin
                        .as_ref()
                        .is_some_and(|(o, held)| held == id || o == &revoked_origin);
                if targets_revoked {
                    pending.target_last_remote_origin = None;
                    pending.target_revoked = true;
                }
            }
            if nav
                .committed
                .last_remote_origin
                .as_ref()
                .is_some_and(|(o, held)| held == id || o == &revoked_origin)
            {
                nav.committed.last_remote_origin = None;
            }
        }
        Some(crate::wireguard::TakenWireguardSelections {
            pending: pending_match,
            committed: committed_match,
        })
    }

    /// Snapshot the committed `(exact_origin, devserver_id)` remote origin.
    pub(crate) fn last_remote_origin_snapshot(&self) -> Option<(String, String)> {
        lock_or_recover(&self.navigation_lock)
            .committed
            .last_remote_origin
            .clone()
    }

    /// Atomically snapshot both the parked remote origin and committed URL
    /// origin for navigation filtering.
    pub(crate) fn parked_and_committed_origins(&self) -> (Option<String>, Option<String>) {
        let nav = lock_or_recover(&self.navigation_lock);
        let parked = nav
            .committed
            .last_remote_origin
            .as_ref()
            .map(|(origin, _)| origin.clone());
        let shown = nav
            .committed
            .url
            .as_ref()
            .and_then(crate::navigation::http_origin);
        (parked, shown)
    }

    /// Update the committed `last_remote_origin` entry directly (used by boot
    /// and recovery helpers when no navigation is in flight).
    #[cfg(test)]
    pub(crate) fn set_committed_last_remote_origin(&self, origin: Option<(String, String)>) {
        lock_or_recover(&self.navigation_lock)
            .committed
            .last_remote_origin = origin;
    }

    /// Whether the committed page on `"main"` is the native Computers error
    /// page.
    pub(crate) fn is_computers_error_page(&self) -> bool {
        lock_or_recover(&self.navigation_lock)
            .committed
            .computers_error_page
    }

    /// A delayed return from the native page must never replace a newer navigation.
    pub(crate) fn parked_launcher_ticket(&self) -> Option<NavigationTicket> {
        let nav = lock_or_recover(&self.navigation_lock);
        (nav.committed.computers_error_page && nav.pending.is_none()).then_some(NavigationTicket {
            page_generation: nav.committed.committed_gen,
            navigation_epoch: nav.navigation_epoch,
        })
    }

    /// Initialize `"main"`'s committed document state at boot right after
    /// building the WebView.
    pub(crate) fn init_boot_committed_document(&self, url: url::Url, computers_error_page: bool) {
        let mut nav = lock_or_recover(&self.navigation_lock);
        nav.committed.url = Some(url);
        nav.committed.computers_error_page = computers_error_page;
    }

    /// Retire the old document on both destruction and direct scene replacement.
    /// A scene can reconnect without a matching destruction callback.
    pub(crate) fn reset_main_document(&self, url: Option<url::Url>, computers_error_page: bool) {
        let (notify, departure) = {
            let mut nav = lock_or_recover(&self.navigation_lock);
            let departure = nav.pending.take().and_then(|p| p.departure_tx);
            #[cfg(any(target_os = "ios", target_os = "android", test))]
            {
                nav.stopping_dispatch = None;
            }
            nav.deferred_retirement = None;
            nav.non_parking_reload = None;
            nav.navigation_epoch = nav.navigation_epoch.saturating_add(1);
            nav.native_incarnation = nav.native_incarnation.saturating_add(1);
            nav.committed.committed_gen = nav.committed.committed_gen.saturating_add(1);
            nav.committed.url = url;
            nav.committed.selected_wireguard = None;
            nav.committed.last_remote_origin = None;
            nav.committed.computers_error_page = computers_error_page;
            nav.committed.document_support = crate::close_preflight::DocumentSupport::Unregistered;
            nav.committed.launcher_listening = false;
            self.close_preflight.retire_active();
            *lock_or_recover(&self.web_content_termination) = WebContentTerminationState::default();
            (Arc::clone(&nav.committed.support_notify), departure)
        };
        if let Some(tx) = departure {
            let _ = tx.send(false);
        }
        notify.notify_waiters();
        {
            let _events = lock_or_recover(&self.recovery_event_lock);
            *lock_or_recover(&self.main_transport_state) = None;
        }
        crate::close_preflight::reset_back_request_if_stale(self, None);
    }

    /// Whether a WebContent termination reload is still pending for `"main"`.
    pub(crate) fn has_pending_web_content_termination(&self) -> bool {
        let committed_gen = self.committed_gen();
        lock_or_recover(&self.web_content_termination).pending_gen == Some(committed_gen)
    }

    /// Snapshot `(committed_gen, document_support)` for the current committed
    /// document.
    #[cfg(test)]
    pub(crate) fn document_support_snapshot(
        &self,
    ) -> (u64, crate::close_preflight::DocumentSupport) {
        let nav = lock_or_recover(&self.navigation_lock);
        (
            nav.committed.committed_gen,
            nav.committed.document_support.clone(),
        )
    }

    /// Whether a dispatched navigation is currently awaiting commit.
    pub(crate) fn has_pending_navigation(&self) -> bool {
        lock_or_recover(&self.navigation_lock).pending.is_some()
    }

    /// Record the remote server version reported for `origin` as a boot-wait
    /// hint.
    pub(crate) fn record_remote_origin_version(&self, origin: String, version: String) {
        lock_or_recover(&self.remote_origin_versions).insert(origin, version);
    }

    /// Read the cached remote server version hint for `origin`.
    pub(crate) fn remote_origin_version(&self, origin: &str) -> Option<String> {
        lock_or_recover(&self.remote_origin_versions)
            .get(origin)
            .cloned()
    }

    #[cfg(test)]
    pub(crate) fn set_committed_url_for_test(&self, url: Option<url::Url>) {
        lock_or_recover(&self.navigation_lock).committed.url = url;
    }

    #[cfg(test)]
    pub(crate) fn set_selected_wireguard_for_test(
        &self,
        selected: Option<crate::wireguard::Selected>,
    ) {
        lock_or_recover(&self.navigation_lock)
            .committed
            .selected_wireguard = selected;
    }

    #[cfg(test)]
    pub(crate) fn clear_selected_wireguard_for_test(&self) {
        lock_or_recover(&self.navigation_lock)
            .committed
            .selected_wireguard = None;
    }

    #[cfg(test)]
    pub(crate) fn set_defer_mock_commit_for_test(&self, defer: bool) {
        self.defer_mock_commit
            .store(defer, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn defer_mock_commit(&self) -> bool {
        self.defer_mock_commit
            .load(std::sync::atomic::Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn set_uncommitted_bound_for_test(&self, bound: Option<std::time::Duration>) {
        *lock_or_recover(&self.uncommitted_bound_for_test) = bound;
    }

    #[cfg(test)]
    pub(crate) fn uncommitted_bound(&self) -> std::time::Duration {
        lock_or_recover(&self.uncommitted_bound_for_test)
            .unwrap_or(crate::close_preflight::UNCOMMITTED_DEPARTURE_BOUND)
    }

    pub(crate) fn replace_devserver_cancel(&self, id: &str) -> tokio_util::sync::CancellationToken {
        let next = tokio_util::sync::CancellationToken::new();
        if let Some(prev) = self
            .devserver_cancels
            .lock()
            .unwrap()
            .insert(id.to_string(), next.clone())
        {
            prev.cancel();
        }
        next
    }

    pub(crate) fn cancel_devserver(&self, id: &str) {
        if let Some(token) = self.devserver_cancels.lock().unwrap().remove(id) {
            token.cancel();
        }
    }

    /// Start one connect under the same commit lock as Abandon, so a cancel
    /// cannot land between the connecting mark and its token.
    pub(crate) fn begin_devserver_connect(
        &self,
        id: &str,
        generation: u64,
    ) -> Result<Option<Arc<tokio_util::sync::CancellationToken>>, String> {
        let _commit = self.native_policy_commit.lock().unwrap();
        crate::require_connect_generation(self, id, generation)?;
        if self.devservers.is_connected(id) {
            return Ok(None);
        }
        if !self
            .devserver_connecting
            .lock()
            .unwrap()
            .insert(id.to_string())
        {
            return Err("the devserver is already reconnecting".into());
        }
        let cancel = Arc::new(tokio_util::sync::CancellationToken::new());
        self.devserver_attempts
            .lock()
            .unwrap()
            .insert(id.to_string(), Arc::clone(&cancel));
        Ok(Some(cancel))
    }

    /// An old canceled attempt must not erase a newer attempt's connecting
    /// mark when its future is finally dropped.
    pub(crate) fn finish_devserver_connect(
        &self,
        id: &str,
        cancel: &Arc<tokio_util::sync::CancellationToken>,
    ) {
        let _commit = self.native_policy_commit.lock().unwrap();
        let mut attempts = self.devserver_attempts.lock().unwrap();
        if attempts
            .get(id)
            .is_some_and(|current| Arc::ptr_eq(current, cancel))
        {
            attempts.remove(id);
            self.devserver_connecting.lock().unwrap().remove(id);
        }
    }

    #[cfg(test)]
    pub(crate) fn devserver_cancel_for_test(
        &self,
        id: &str,
    ) -> Option<tokio_util::sync::CancellationToken> {
        self.devserver_cancels.lock().unwrap().get(id).cloned()
    }

    pub(crate) fn cancel_recovery_jobs(&self) {
        {
            let mut jobs = self.recovery_jobs.lock().unwrap();
            let _events = self.recovery_event_lock.lock().unwrap();
            for (_, job) in jobs.drain() {
                job.cancel.cancel();
            }
        }
        self.cancel_listener_recovery();
    }

    pub(crate) fn cancel_listener_recovery(&self) {
        if let Some((_, cancel)) = self.listener_recovery.lock().unwrap().take() {
            cancel.cancel();
        }
    }

    pub(crate) fn cancel_recovery_gateway(&self, id: &str) {
        let mut jobs = self.recovery_jobs.lock().unwrap();
        if let Some(job) = jobs.remove(id) {
            let _events = self.recovery_event_lock.lock().unwrap();
            job.cancel.cancel();
        }
    }

    /// Retire a connection and its background work as one state transition.
    pub(crate) fn remove_devserver(&self, id: &str) -> Option<crate::devserver::DevserverConn> {
        let removed = self.devservers.remove(id);
        self.cancel_devserver(id);
        self.devserver_feed.forget(id);
        self.tunnels.close_for(id);
        removed
    }

    /// The embedded local server, once `.setup()` has started it.
    pub(crate) fn embedded(&self) -> Option<&EmbeddedServer> {
        self.embedded.get()
    }

    pub(crate) fn platform(&self) -> Result<&dyn crate::MobilePlatform, String> {
        self.platform
            .get()
            .map(Arc::as_ref)
            .ok_or_else(|| "mobile platform is not initialized".to_string())
    }

    pub(crate) fn native_policy_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            self.native_policy_locks
                .lock()
                .unwrap()
                .entry(id.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    pub(crate) fn cookie_writer(
        &self,
        origin: &str,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
        let writer = Arc::clone(
            self.native_cookie_writers
                .lock()
                .unwrap()
                .entry(origin.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        );
        writer
            .try_lock_owned()
            .map_err(|_| "a previous gateway cookie write is still pending; connect again".into())
    }

    pub(crate) fn native_policy_generation(&self, id: &str) -> u64 {
        *self
            .native_policy_generations
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_insert(0)
    }

    /// Serialize a final connection or navigation write with Abandon's generation bump.
    pub(crate) fn at_native_policy_generation<T>(
        &self,
        id: &str,
        expected: u64,
        write: impl FnOnce() -> T,
    ) -> Option<T> {
        let _commit = self.native_policy_commit.lock().unwrap();
        if self.native_policy_generation(id) != expected {
            return None;
        }
        Some(write())
    }

    /// Stop the active feed and invalidate every older connect as one commit
    /// boundary. A feed spawned just after this sees its cancelled token.
    pub(crate) fn invalidate_devserver_connect(&self, id: &str) {
        let _commit = self.native_policy_commit.lock().unwrap();
        if let Some(attempt) = self.devserver_attempts.lock().unwrap().remove(id) {
            attempt.cancel();
            self.devserver_connecting.lock().unwrap().remove(id);
        }
        self.cancel_devserver(id);
        let mut generations = self.native_policy_generations.lock().unwrap();
        let generation = generations.entry(id.to_string()).or_insert(0);
        *generation = generation.saturating_add(1);
    }

    /// Whether `id` moved on from the generation a disconnect retired it at:
    /// a connect started or committed since, or another retirement. Read at
    /// the commit boundary, where a connect marks its start and commits.
    pub(crate) fn devserver_moved_on(&self, id: &str, retired: u64) -> bool {
        let _commit = self.native_policy_commit.lock().unwrap();
        self.native_policy_generation(id) != retired
            || self.devservers.is_connected(id)
            || self.devserver_connecting.lock().unwrap().contains(id)
    }

    pub(crate) fn invalidate_gateway_native(&self, gateway: &str) -> Vec<String> {
        let _commit = self.native_policy_commit.lock().unwrap();
        let mut ids = Vec::new();
        for (id, generation) in self.native_policy_generations.lock().unwrap().iter_mut() {
            if crate::gateway::parse_synthesized_id(id).is_some_and(|(held, _, _)| held == gateway)
            {
                *generation += 1;
                ids.push(id.clone());
            }
        }
        ids
    }

    pub(crate) fn bump_native_policy_generation(&self, id: &str) -> u64 {
        let _commit = self.native_policy_commit.lock().unwrap();
        let mut generations = self.native_policy_generations.lock().unwrap();
        let generation = generations.entry(id.to_string()).or_insert(0);
        *generation = generation.saturating_add(1);
        *generation
    }

    /// Record `label` as buried (most recent). Re-burying a label
    /// drops its older entry first so the list holds one entry per
    /// window and recency stays truthful.
    #[cfg(test)]
    pub fn bury_window(&self, label: &str, title: &str) {
        let mut buried = self.buried_windows.lock().unwrap();
        buried.retain(|b| b.label != label);
        buried.push(BuriedWindow {
            label: label.to_string(),
            title: title.to_string(),
        });
    }

    /// Drop `label` from the buried list (unburied or destroyed).
    /// Returns whether an entry was actually removed.
    pub fn remove_buried(&self, label: &str) -> bool {
        let mut buried = self.buried_windows.lock().unwrap();
        let before = buried.len();
        buried.retain(|b| b.label != label);
        buried.len() != before
    }

    /// Mark `label` so its next close request performs an explicit
    /// hide without the red-button confirmation. Set on the main
    /// thread just before `window.close()`; consumed by the close
    /// handler.
    pub fn mark_silent_hide(&self, label: &str) {
        self.silent_hides.lock().unwrap().insert(label.to_string());
    }

    /// Consume the silent-hide flag for `label`. One-shot: a later
    /// close finds no flag and asks for confirmation as usual.
    pub fn take_silent_hide(&self, label: &str) -> bool {
        self.silent_hides.lock().unwrap().remove(label)
    }

    /// (label, title) pairs of every buried window, most recent
    /// first.
    pub fn buried_snapshot(&self) -> Vec<(String, String)> {
        self.buried_windows
            .lock()
            .unwrap()
            .iter()
            .rev()
            .map(|b| (b.label.clone(), b.title.clone()))
            .collect()
    }
}

/// Replace `library_id`'s slice of the active-transfer label set:
/// One live devserver's window snapshot, as its feed task publishes
/// it and the launcher feed reads it.
#[derive(Debug, Default)]
pub struct DevserverWindowSnapshot {
    pub windows: Vec<chan_server::WindowRecord>,
    pub tmux_connections: Vec<chan_server::TmuxConnectionRecord>,
    pub(crate) health: chan_server::connection_reading::ConnectionReading,
    pub(crate) feed_open: bool,
}

impl From<Vec<chan_server::WindowRecord>> for DevserverWindowSnapshot {
    fn from(windows: Vec<chan_server::WindowRecord>) -> Self {
        Self {
            windows,
            tmux_connections: Vec::new(),
            health: Default::default(),
            feed_open: false,
        }
    }
}

/// The native label a window record answers to:
/// `{library_id}::{window_id}`.
pub fn native_label(record: &chan_server::WindowRecord) -> String {
    format!("{}::{}", record.library_id, record.window_id)
}

pub struct ControlTerminalRun {
    pub prefix: String,
}

/// Permit-storing barrier for deterministic async interleaving tests.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestBarrier {
    reached: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Semaphore>,
}

#[cfg(test)]
impl TestBarrier {
    pub(crate) fn new() -> Self {
        Self {
            reached: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Semaphore::new(0)),
        }
    }

    pub(crate) async fn hit(&self) {
        self.reached.notify_one();
        let _ = self.release.acquire().await;
    }

    pub(crate) async fn wait_reached(&self) {
        self.reached.notified().await;
    }

    pub(crate) fn release(&self) {
        self.release.close();
    }
}
/// One buried (hidden, not closed) window: see `AppState::buried_windows`.
#[derive(Debug, Clone)]
pub struct BuriedWindow {
    /// Tauri window label.
    pub label: String,
    /// The window's title at bury time.
    pub title: String,
}
/// The launcher's connected-devserver feed source: aggregates every
/// connected devserver's live window snapshot and cached workspace rows so the
/// embedded host merges them into the local launcher surface (one launcher lists
/// local + remote alike). Installed on the host via
/// `WorkspaceHost::install_devserver_feed`; the desktop registers a devserver on
/// connect (`connect_devserver_impl`) and drops it on disconnect
/// (`teardown_devserver_connection`). The trait reads are sync: the window
/// snapshots are the SAME `Arc<Mutex<...>>` each devserver poll task
/// writes, and the async-fetched workspaces are served from a cache a per-devserver
/// poll task refreshes.
#[derive(Default)]
pub struct DevserverFeed {
    /// Devserver id -> its live window snapshot (shared with the watcher feed task).
    windows: Mutex<HashMap<String, Arc<Mutex<DevserverWindowSnapshot>>>>,
    /// Devserver id -> its cached served workspaces (refreshed by the poll task).
    workspaces: Mutex<HashMap<String, Vec<chan_server::LauncherWorkspace>>>,
    /// Devserver id -> its cached pane-highlight colour (its own remote
    /// `LocalColorStore` value, refreshed by the poll task). Absent = no colour
    /// (default accent). Surfaced through `pane_color` so a devserver window's
    /// `?pane=` injects that devserver's own colour.
    colors: Mutex<HashMap<String, String>>,
    /// Devserver id -> its remote `library_id`, cached once learned from a window.
    /// `library_id_of` falls back to this so `entry_from_devserver` (the
    /// launcher's `DevserverEntry`) and the workspace poll still resolve the
    /// library_id when the live window feed is momentarily empty (no windows yet).
    /// Survives disconnect (the same devserver keeps its library_id on reconnect).
    library_ids: Mutex<HashMap<String, String>>,
    /// Devserver id -> its self-reported OS (`os` family, optional `pretty_name`),
    /// cached from the `DevserverInfo` probe at connect so `entry_from_devserver`
    /// resolves the launcher's machine icon. Like `library_ids`, it survives
    /// disconnect (the OS does not change across a reconnect).
    os: Mutex<HashMap<String, (String, Option<String>)>>,
    /// Native labels of devserver windows the desktop has LOCALLY buried.
    /// `windows()` overrides their `connected` to false so the launcher dot
    /// reflects hidden the moment they're hidden -- the desktop's bury state is the
    /// truth for the dot (a workspace window's remote `/ws` push agrees, but a
    /// standalone terminal on the shared `/terminal` tenant never pushes
    /// `connected:false`, so its dot hung without this).
    buried: Mutex<std::collections::HashSet<String>>,
    /// Devserver ids whose connection is DOWN: the control script exited, or
    /// the workspace poll finds the transport unreachable. `windows()` and
    /// `workspaces()` serve NO rows for a down devserver, so the launcher
    /// cannot offer open / hide / manage on workspaces it cannot reach. The
    /// caches stay intact underneath; the rows return the moment the flag
    /// clears (poll recovery or a fresh connect).
    down: Mutex<std::collections::HashSet<String>>,
    /// Devserver ids whose window/color FEED sockets are down (N consecutive
    /// feed reconnect failures) while the connection record still exists -- the
    /// post-sleep half-open zombie. Kept SEPARATE from `down` (the workspace
    /// poll's fresh-TCP set): the poll heals on a fresh dial every 5s and would
    /// fight a watchdog-driven bit, so the feed watchdog owns this flag and
    /// `entry_from_devserver` maps it to `DevserverStatus::Unreachable`.
    unreachable: Mutex<std::collections::HashSet<String>>,
    /// What paces every devserver feed's pings. Each connection's reading
    /// rides its window snapshot, so it leaves with `forget`.
    pacer: crate::connection_health::ProbePacer,
}

impl DevserverFeed {
    /// Track a freshly-connected devserver's window snapshot so `windows()` sees
    /// it; the `Arc` is shared with the per-devserver poll task.
    pub(crate) fn register_windows(
        &self,
        id: String,
        snapshot: Arc<Mutex<DevserverWindowSnapshot>>,
    ) {
        self.windows.lock().unwrap().insert(id, snapshot);
    }

    /// Replace a connected devserver's cached window records in place while
    /// preserving any `tmux_connections`. Returns whether the window list
    /// changed.
    pub(crate) fn replace_windows(
        &self,
        id: &str,
        windows: Vec<chan_server::WindowRecord>,
    ) -> bool {
        let Some(snapshot) = self.windows.lock().unwrap().get(id).cloned() else {
            return false;
        };
        if let Some(lib_id) = windows.first().map(|w| w.library_id.clone()) {
            self.seed_library_id(id.to_string(), lib_id);
        }
        let mut snap = snapshot.lock().unwrap();
        if snap.windows == windows {
            return false;
        }
        snap.windows = windows;
        true
    }

    /// Replace a connected devserver's cached tmux connections in place while
    /// preserving its window list. Returns whether the tmux connection list
    /// changed.
    pub(crate) fn replace_tmux_connections(
        &self,
        id: &str,
        tmux_connections: Vec<chan_server::TmuxConnectionRecord>,
    ) -> bool {
        let Some(snapshot) = self.windows.lock().unwrap().get(id).cloned() else {
            return false;
        };
        if self.library_id_of(id).as_deref().unwrap_or("").is_empty() {
            if let Some(lib_id) = tmux_connections
                .first()
                .map(|t| t.library_id.clone())
                .filter(|lib_id| !lib_id.is_empty())
            {
                self.seed_library_id(id.to_string(), lib_id);
            }
        }
        let mut snap = snapshot.lock().unwrap();
        if snap.tmux_connections == tmux_connections {
            return false;
        }
        snap.tmux_connections = tmux_connections;
        true
    }

    /// Seed a devserver's remote `library_id` into the cache so `library_id_of`
    /// resolves even when the live window snapshot is empty.
    pub(crate) fn seed_library_id(&self, id: String, library_id: String) {
        self.library_ids.lock().unwrap().insert(id, library_id);
    }

    /// Seed a devserver's self-reported OS from the connect probe so the launcher
    /// machine icon resolves on first render.
    pub(crate) fn seed_os(&self, id: String, os: String, pretty_name: Option<String>) {
        self.os.lock().unwrap().insert(id, (os, pretty_name));
    }

    /// The cached OS (`os` family, optional `pretty_name`) of a devserver, or
    /// `None` before its first connect. Survives disconnect (kept by `forget`).
    pub(crate) fn os_of(&self, id: &str) -> Option<(String, Option<String>)> {
        self.os.lock().unwrap().get(id).cloned()
    }

    /// Replace a devserver's cached workspace rows.
    pub(crate) fn set_workspaces(&self, id: String, rows: Vec<chan_server::LauncherWorkspace>) {
        self.workspaces.lock().unwrap().insert(id, rows);
    }

    /// Replace a devserver's cached colour. `None` clears it (default accent).
    /// Returns whether the stored value changed.
    pub(crate) fn set_color(&self, id: String, color: Option<String>) -> bool {
        let mut colors = self.colors.lock().unwrap();
        if colors.get(&id).cloned() == color {
            return false;
        }
        match color {
            Some(c) => {
                colors.insert(id, c);
            }
            None => {
                colors.remove(&id);
            }
        }
        true
    }

    /// Drop a disconnected devserver from the per-connection feeds (windows +
    /// workspace + colour). KEEPS `library_ids` (the same
    /// devserver keeps its id on reconnect). Clears its buried-label overrides so
    /// a reconnect doesn't show its reopened windows as hidden. The control
    /// terminal is not a desktop feed record (it is a chan-library registry
    /// row); its reap is `reap_control_window` on the connect-script PTY exit /
    /// teardown, not a `forget` drop.
    pub(crate) fn forget(&self, id: &str) {
        self.windows.lock().unwrap().remove(id);
        self.workspaces.lock().unwrap().remove(id);
        self.colors.lock().unwrap().remove(id);
        self.down.lock().unwrap().remove(id);
        self.unreachable.lock().unwrap().remove(id);
        if let Some(library_id) = self.library_ids.lock().unwrap().get(id).cloned() {
            let prefix = format!("{library_id}::");
            self.buried
                .lock()
                .unwrap()
                .retain(|l| !l.starts_with(&prefix));
        }
    }

    /// The remote `library_id` of a connected devserver. Learned from the live
    /// window snapshot and cached: on reconnect the snapshot can be empty for
    /// a moment (no windows yet), so fall back to the cached value -- otherwise the
    /// control record (which needs the library_id) wouldn't emit until a later
    /// window arrives.
    pub(crate) fn library_id_of(&self, id: &str) -> Option<String> {
        let from_snapshot = self.windows.lock().unwrap().get(id).and_then(|s| {
            s.lock()
                .unwrap()
                .windows
                .first()
                .map(|r| r.library_id.clone())
        });
        if let Some(lib) = from_snapshot {
            self.library_ids
                .lock()
                .unwrap()
                .insert(id.to_string(), lib.clone());
            return Some(lib);
        }
        self.library_ids.lock().unwrap().get(id).cloned()
    }

    /// Flip a devserver's DOWN state (connection lost / control script exited,
    /// vs recovered / reconnected). Returns whether it changed, so the caller
    /// fires the library-change signal only on a real flip.
    pub(crate) fn set_down(&self, id: &str, down: bool) -> bool {
        let mut set = self.down.lock().unwrap();
        if down {
            set.insert(id.to_string())
        } else {
            set.remove(id)
        }
    }

    /// Whether this devserver is marked down, so `windows()`,
    /// `workspaces()` and `tmux_connections()` serve none of its rows.
    pub(crate) fn is_down(&self, id: &str) -> bool {
        self.down.lock().unwrap().contains(id)
    }

    /// Flip a devserver's UNREACHABLE state (its window feed socket is down
    /// while the connection record still exists). Returns whether it changed.
    pub(crate) fn set_unreachable(&self, id: &str, unreachable: bool) -> bool {
        let mut set = self.unreachable.lock().unwrap();
        if unreachable {
            set.insert(id.to_string())
        } else {
            set.remove(id)
        }
    }

    /// Whether this devserver's feed sockets are currently marked unreachable.
    pub(crate) fn is_unreachable(&self, id: &str) -> bool {
        self.unreachable.lock().unwrap().contains(id)
    }

    /// Current connection health reading for `id`, or `None` with no face to show.
    pub(crate) fn connection_health(&self, id: &str) -> Option<chan_server::ConnectionHealth> {
        use chan_server::connection_reading::Clock;
        let snapshot = self.windows.lock().unwrap().get(id).cloned()?;
        let mut snapshot = snapshot.lock().unwrap();
        let now = chan_server::connection_reading::SystemClock.now();
        snapshot.health.health(now)
    }

    /// The pace every devserver feed's pings follow.
    pub(crate) fn probe_pace(
        &self,
    ) -> tokio::sync::watch::Receiver<chan_server::connection_reading::ProbePace> {
        self.pacer.subscribe()
    }

    /// Record whether the mobile app is in the foreground.
    pub(crate) fn set_focused(&self, focused: bool) {
        self.pacer.set_focused(focused);
    }

    /// Ask every answered devserver feed for one immediate ping.
    pub(crate) fn ping_now(&self) {
        self.pacer.ping_now();
    }

    /// Native labels for the latest connected-devserver window snapshots. This
    /// lets launcher bridge ops resolve a bare `window_id` even when the remote
    /// window is server-hidden and has no live or locally-buried native label.
    pub(crate) fn window_labels(&self) -> Vec<String> {
        self.windows
            .lock()
            .unwrap()
            .values()
            .flat_map(|snapshot| {
                snapshot
                    .lock()
                    .unwrap()
                    .windows
                    .iter()
                    .map(native_label)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Current devserver window record for a composite native label, plus the
    /// owning devserver id. Used by native window actions that must rebuild a
    /// watched remote webview from the latest per-window tenant token.
    pub(crate) fn record_for_native_label(
        &self,
        label: &str,
    ) -> Option<(String, chan_server::WindowRecord)> {
        self.windows.lock().unwrap().iter().find_map(|(id, snap)| {
            snap.lock()
                .unwrap()
                .windows
                .iter()
                .find(|r| native_label(r) == label)
                .cloned()
                .map(|record| (id.clone(), record))
        })
    }

    /// Current devserver window record for a BARE `window_id`, plus the owning
    /// devserver id -- the `cs window rm` resolution, where only the id (no
    /// composite label) crosses the bridge. Window ids are random hex minted
    /// per library, so a cross-library collision is theoretical; the first
    /// match wins.
    pub(crate) fn record_for_window_id(
        &self,
        window_id: &str,
    ) -> Option<(String, chan_server::WindowRecord)> {
        self.windows.lock().unwrap().iter().find_map(|(id, snap)| {
            snap.lock()
                .unwrap()
                .windows
                .iter()
                .find(|r| r.window_id == window_id)
                .cloned()
                .map(|record| (id.clone(), record))
        })
    }

    /// The devserver id owning `library_id`, learned from live window snapshots
    /// or the cached library id seeded at connect. The reverse of
    /// [`library_id_of`](Self::library_id_of); window-label actions use it so a
    /// disconnect overlay still resolves after the live snapshot is hidden or
    /// retired.
    pub(crate) fn devserver_id_for_library(&self, library_id: &str) -> Option<String> {
        if let Some(id) = self.windows.lock().unwrap().iter().find_map(|(id, snap)| {
            snap.lock()
                .unwrap()
                .windows
                .iter()
                .any(|r| r.library_id == library_id)
                .then(|| id.clone())
        }) {
            return Some(id);
        }
        self.library_ids
            .lock()
            .unwrap()
            .iter()
            .find_map(|(id, cached)| (cached == library_id).then(|| id.clone()))
    }
}

impl chan_server::DevserverFeedSource for DevserverFeed {
    fn tmux_connections(&self) -> Vec<chan_server::TmuxConnectionRecord> {
        let down = self.down.lock().unwrap().clone();
        self.windows
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| !down.contains(*id))
            .flat_map(|(_, snapshot)| snapshot.lock().unwrap().tmux_connections.clone())
            .collect()
    }

    fn windows(&self) -> Vec<chan_server::WindowRecord> {
        // A DOWN devserver (script exited / transport unreachable) serves no
        // window rows at all: every launcher affordance on them (open / hide /
        // focus) needs the connection that is gone.
        let down = self.down.lock().unwrap().clone();
        let mut records: Vec<chan_server::WindowRecord> = self
            .windows
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| !down.contains(*id))
            .flat_map(|(_, snapshot)| snapshot.lock().unwrap().windows.clone())
            .collect();
        // While this desktop has buried a window, report it to the launcher as
        // disconnected with no holder list because the closed webview cannot
        // identify any other client's socket.
        {
            let buried = self.buried.lock().unwrap();
            if !buried.is_empty() {
                for r in records.iter_mut() {
                    if buried.contains(&native_label(r)) {
                        r.connected = false;
                        r.holders = None;
                    }
                }
            }
        }
        // The control terminal is not synthesized here: it is a
        // real chan-library registry row (minted by `mint_control_window` under the
        // devserver's `library_id`, `control:true`), so it already rides the
        // registry snapshot that `assemble_window_records` merges -- no desktop-side
        // append.
        records
    }

    fn workspaces(&self) -> Vec<chan_server::LauncherWorkspace> {
        // Mirror `windows()`: a DOWN devserver serves no workspace rows, so
        // the launcher cannot offer on/off/forget on workspaces it cannot
        // reach. The cache underneath survives for the recovery re-render.
        let down = self.down.lock().unwrap().clone();
        self.workspaces
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| !down.contains(*id))
            .flat_map(|(_, rows)| rows.clone())
            .collect()
    }

    fn pane_color(&self, library_id: &str) -> Option<String> {
        // The colour of the connected devserver owning `library_id` -- its own
        // cached `LocalColorStore` value. `WorkspaceHost::pane_color` delegates
        // here for `lib-<hex>` ids; `None` -> the editor's default accent.
        let id = self.devserver_id_for_library(library_id)?;
        self.colors.lock().unwrap().get(&id).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chan_server::DevserverFeedSource;

    fn sample_window(library_id: &str, window_id: &str, prefix: &str) -> chan_server::WindowRecord {
        chan_server::WindowRecord {
            window_id: window_id.to_string(),
            library_id: library_id.to_string(),
            kind: chan_server::WindowKind::Workspace,
            title: "notes Window 1".to_string(),
            ordinal: 1,
            label: "notes".to_string(),
            workspace_path: Some("/srv/notes".to_string()),
            prefix: prefix.to_string(),
            token: "tok".to_string(),
            persisted: true,
            connected: true,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: false,
            origin: chan_server::WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        }
    }

    fn sample_workspace(
        devserver_id: &str,
        library_id: Option<&str>,
    ) -> chan_server::LauncherWorkspace {
        chan_server::LauncherWorkspace {
            workspace_id: "notes-1a2b".to_string(),
            path: "/srv/notes".to_string(),
            status: chan_server::WorkspaceStatus::Running,
            error: None,
            label: "notes".to_string(),
            on: true,
            library_id: library_id.map(str::to_string),
            devserver_id: Some(devserver_id.to_string()),
            prefix: "notes-1a2b".to_string(),
        }
    }

    #[test]
    fn native_policy_generation_defaults_to_zero_and_bumps_monotonically() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = AppState::with_store(store);
        assert_eq!(state.native_policy_generation("gw:1"), 0);
        assert_eq!(state.bump_native_policy_generation("gw:1"), 1);
        assert_eq!(state.native_policy_generation("gw:1"), 1);
        assert_eq!(state.bump_native_policy_generation("gw:1"), 2);
        assert_eq!(state.native_policy_generation("gw:1"), 2);
        assert_eq!(state.native_policy_generation("gw:2"), 0);
    }

    #[test]
    fn canceled_connect_cannot_clear_a_new_connecting_mark() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = AppState::with_store(store);
        let id = "gw:owner:server";
        let old = state.begin_devserver_connect(id, 0).unwrap().unwrap();
        state.invalidate_devserver_connect(id);
        assert!(old.is_cancelled());
        assert!(!state.devserver_connecting.lock().unwrap().contains(id));

        let new = state.begin_devserver_connect(id, 1).unwrap().unwrap();
        state.finish_devserver_connect(id, &old);
        assert!(state.devserver_connecting.lock().unwrap().contains(id));
        assert!(!new.is_cancelled());
        state.finish_devserver_connect(id, &new);
        assert!(!state.devserver_connecting.lock().unwrap().contains(id));
    }

    #[test]
    fn devserver_feed_writers_populate_lookup_and_survive_forget_as_expected() {
        let feed = DevserverFeed::default();
        feed.seed_library_id("gw:1".into(), "lib-aa11".into());
        assert_eq!(feed.library_id_of("gw:1").as_deref(), Some("lib-aa11"));
        assert_eq!(
            feed.devserver_id_for_library("lib-aa11").as_deref(),
            Some("gw:1")
        );

        feed.seed_os("gw:1".into(), "linux".into(), None);
        assert_eq!(feed.os_of("gw:1"), Some(("linux".into(), None)));
        assert!(feed.set_color("gw:1".into(), Some("#112233".into())));
        assert!(!feed.set_color("gw:1".into(), Some("#112233".into())));
        assert_eq!(feed.pane_color("lib-aa11").as_deref(), Some("#112233"));

        let win = sample_window("lib-aa11", "w-99", "/notes-1a2b");
        let snap = Arc::new(Mutex::new(DevserverWindowSnapshot::from(vec![win.clone()])));
        feed.register_windows("gw:1".into(), snap);
        feed.set_workspaces(
            "gw:1".into(),
            vec![sample_workspace("gw:1", Some("lib-aa11"))],
        );

        assert_eq!(feed.windows(), vec![win.clone()]);
        assert_eq!(feed.workspaces().len(), 1);
        assert_eq!(
            feed.record_for_window_id("w-99"),
            Some(("gw:1".to_string(), win.clone()))
        );
        assert_eq!(
            feed.record_for_native_label("lib-aa11::w-99"),
            Some(("gw:1".to_string(), win))
        );

        // Down hides windows and workspaces without dropping cached rows.
        assert!(!feed.is_down("gw:1"));
        assert!(feed.set_down("gw:1", true));
        assert!(feed.is_down("gw:1"));
        assert!(feed.windows().is_empty());
        assert!(feed.workspaces().is_empty());
        assert!(feed.set_down("gw:1", false));
        assert!(!feed.is_down("gw:1"));
        assert_eq!(feed.windows().len(), 1);
        assert_eq!(feed.workspaces().len(), 1);

        // Forget clears windows, workspaces, and color while retaining library_id and OS.
        feed.forget("gw:1");
        assert!(feed.windows().is_empty());
        assert!(feed.workspaces().is_empty());
        assert_eq!(feed.pane_color("lib-aa11"), None);
        assert_eq!(feed.library_id_of("gw:1").as_deref(), Some("lib-aa11"));
        assert_eq!(feed.os_of("gw:1"), Some(("linux".into(), None)));
    }

    #[test]
    fn replace_windows_updates_snapshot_preserves_tmux_and_reports_change() {
        let feed = DevserverFeed::default();
        let initial = sample_window("lib-aa11", "w-1", "/notes");
        let tmux = chan_server::TmuxConnectionRecord {
            connection: "term-1".into(),
            library_id: "lib-aa11".into(),
            origin: chan_server::TmuxOrigin {
                program: "tmux".into(),
                command: None,
                local: true,
            },
            version: "3.4".into(),
            session: None,
            windows: Vec::new(),
            window_cap: 8,
            errors: Vec::new(),
            control_window: "w-ctrl".into(),
        };
        let snap = Arc::new(Mutex::new(DevserverWindowSnapshot {
            windows: vec![initial.clone()],
            tmux_connections: vec![tmux.clone()],
            ..Default::default()
        }));
        feed.register_windows("gw:1".into(), Arc::clone(&snap));

        let mut updated = sample_window("lib-bb22", "w-2", "/other");
        updated.hidden = true;
        assert!(feed.replace_windows("gw:1", vec![updated.clone()]));
        assert!(!feed.replace_windows("gw:1", vec![updated.clone()]));
        assert!(!feed.replace_windows("gw:unknown", vec![updated.clone()]));

        assert_eq!(feed.windows(), vec![updated]);
        assert_eq!(feed.tmux_connections(), vec![tmux]);
        assert_eq!(feed.library_id_of("gw:1").as_deref(), Some("lib-bb22"));
    }

    #[test]
    fn replace_tmux_connections_updates_snapshot_seeds_library_id_and_reports_change() {
        let feed = DevserverFeed::default();
        let snap = Arc::new(Mutex::new(DevserverWindowSnapshot::default()));
        feed.register_windows("gw:1".into(), Arc::clone(&snap));
        assert_eq!(feed.library_id_of("gw:1"), None);

        let tmux = chan_server::TmuxConnectionRecord {
            connection: "term/one".into(),
            library_id: "lib-tmux1".into(),
            origin: chan_server::TmuxOrigin {
                program: "tmux".into(),
                command: Some("tmux -CC".into()),
                local: true,
            },
            version: "3.4".into(),
            session: Some(chan_server::TmuxSessionStatus {
                id: "$0".into(),
                name: "main".into(),
            }),
            windows: Vec::new(),
            window_cap: 8,
            errors: Vec::new(),
            control_window: "w-ctrl".into(),
        };

        assert!(feed.replace_tmux_connections("gw:1", vec![tmux.clone()]));
        assert!(!feed.replace_tmux_connections("gw:1", vec![tmux.clone()]));
        assert!(!feed.replace_tmux_connections("gw:unknown", vec![tmux.clone()]));
        assert_eq!(feed.tmux_connections(), vec![tmux]);
        assert_eq!(feed.library_id_of("gw:1").as_deref(), Some("lib-tmux1"));
    }
}

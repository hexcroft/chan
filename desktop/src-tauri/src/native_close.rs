//! Decisions for one native window, before any session or registry discard.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, WebviewWindow};

use crate::close_preflight::{
    self, ExpectedNativeTarget, FinalizeIntent, FinalizeStatus, HideClassification,
    LocalFinalizeArgs, PrepareStepOutcome, PreparedTarget,
};
use crate::devserver::RequestError;
use crate::preflight_driver::{DesktopActionHost, PreflightPageHost, TauriReloadHost};
use crate::{last_window, AppState};

#[derive(Default)]
struct ExitHoldState {
    closing: usize,
    exit_requested_while_closing: bool,
    on_exit_released: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
pub(crate) struct NativeCloses {
    windows: Mutex<HashMap<String, NativeWindow>>,
    exit_hold: Mutex<ExitHoldState>,
}

pub(crate) struct Closing<'a> {
    exit_hold: &'a Mutex<ExitHoldState>,
    released: bool,
}

impl Closing<'_> {
    /// Release the exit hold immediately before the caller explicitly triggers
    /// last-window quit so the drop callback does not fire a duplicate retry.
    pub(crate) fn release_for_quit(mut self) {
        self.released = true;
        let mut hold = self.exit_hold.lock().unwrap_or_else(|e| e.into_inner());
        hold.closing = hold.closing.saturating_sub(1);
        if hold.closing == 0 {
            hold.exit_requested_while_closing = false;
        }
    }
}

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let callback = {
            let mut hold = self.exit_hold.lock().unwrap_or_else(|e| e.into_inner());
            hold.closing = hold.closing.saturating_sub(1);
            if hold.closing == 0 && std::mem::take(&mut hold.exit_requested_while_closing) {
                hold.on_exit_released.clone()
            } else {
                None
            }
        };
        if let Some(cb) = callback {
            cb();
        }
    }
}

struct NativeWindow {
    identity: String,
    pending: Option<Pending>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct DocSnapshot {
    identity: Option<(u64, u64)>,
    support: Option<close_preflight::DocumentSupport>,
}

impl DocSnapshot {
    fn registered_document_id(&self) -> Option<&str> {
        match self.support.as_ref() {
            Some(close_preflight::DocumentSupport::Registered { document_id, .. }) => {
                Some(document_id.as_str())
            }
            _ => None,
        }
    }

    fn is_blocked_support(&self) -> bool {
        matches!(
            self.support,
            Some(
                close_preflight::DocumentSupport::ConflictUnverified
                    | close_preflight::DocumentSupport::SettledInert
            )
        )
    }
}

#[derive(Clone)]
struct Pending {
    decision: Decision,
    native_window: String,
    occupancy: String,
    reading: last_window::Reading,
    exit: Option<chan_server::NativeTerminalClaim>,
    page: Option<crate::serve::PageReading>,
    document_edit_revision: Option<u64>,
    doc: DocSnapshot,
}

impl Pending {
    fn current(
        &self,
        occupancy: &str,
        reading: Option<last_window::Reading>,
        exit: Option<&chan_server::NativeTerminalClaim>,
        document_edit_revision: Option<u64>,
        doc: &DocSnapshot,
    ) -> bool {
        if !self.decision.close_redirects_to_host && doc.is_blocked_support() {
            return false;
        }
        let doc_matches = self.doc.identity == doc.identity
            && self
                .doc
                .registered_document_id()
                .is_none_or(|expected| doc.registered_document_id() == Some(expected))
            && (self.decision.close_redirects_to_host || self.doc.support == doc.support);
        self.occupancy == occupancy
            && reading == Some(self.reading)
            && self
                .exit
                .as_ref()
                .is_none_or(|expected| exit == Some(expected))
            && self.document_edit_revision == document_edit_revision
            && doc_matches
    }

    /// The registered page identity `finalize` may freeze: only when it asks
    /// for proof of the very document and edit revision this decision was
    /// read against.
    fn proves(
        &self,
        document_edit_revision: Option<u64>,
        finalize: &LocalFinalizeArgs,
    ) -> Option<(u64, u64)> {
        let identity = self.doc.identity?;
        (self.doc.registered_document_id() == Some(finalize.document_id.as_str())
            && document_edit_revision == Some(finalize.expected_document_edit_revision))
        .then_some(identity)
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Decision {
    pub(crate) id: String,
    pub(crate) last_shown: bool,
    pub(crate) other_sessions: usize,
    terminal_exit: bool,
    /// A control terminal's Close tears its devserver down through the host's
    /// aggregate preflight, so the page asks nothing locally for it.
    pub(crate) close_redirects_to_host: bool,
    /// What the overlay's Hide does to this window, read with the decision.
    pub(crate) hide_consequence: HideClassification,
}

#[derive(Debug, Deserialize)]
pub(crate) struct MovedTerminal {
    session: Option<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Answer {
    Closed,
    Kept,
    Stale,
    /// The owning remote close left and its answer was lost or failed after
    /// the page's final proof: the window may or may not be gone on its owner.
    Indeterminate,
}

impl NativeCloses {
    /// Atomically check whether a last-window native close currently holds
    /// exit; if so, latch a deferred exit retry so releasing the hold invokes
    /// the registered `on_exit_released` callback instead of stranding a
    /// 0-window process.
    pub(crate) fn defer_exit_if_closing(&self) -> bool {
        let mut hold = self.exit_hold.lock().unwrap_or_else(|e| e.into_inner());
        if hold.closing > 0 {
            hold.exit_requested_while_closing = true;
            return true;
        }
        false
    }

    /// Install the callback invoked when the last [`Closing`] guard drops after
    /// an exit trigger arrived while the hold was active.
    pub(crate) fn set_on_exit_released<F>(&self, callback: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.exit_hold
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_exit_released = Some(Arc::new(callback));
    }

    pub(crate) fn hold_exit(&self) -> Closing<'_> {
        let mut hold = self.exit_hold.lock().unwrap_or_else(|e| e.into_inner());
        hold.closing = hold.closing.saturating_add(1);
        Closing {
            exit_hold: &self.exit_hold,
            released: false,
        }
    }

    /// Called before build/navigation. A destroy retires the identity, so a
    /// later surface at the same label cannot answer the old surface's question.
    pub(crate) fn identity(&self, label: &str) -> String {
        self.windows
            .lock()
            .unwrap()
            .entry(label.to_owned())
            .or_insert_with(|| NativeWindow {
                identity: uuid::Uuid::new_v4().to_string(),
                pending: None,
            })
            .identity
            .clone()
    }

    /// Read the active surface identity for `label` without minting one.
    pub(crate) fn current_identity(&self, label: &str) -> Option<String> {
        self.windows
            .lock()
            .unwrap()
            .get(label)
            .map(|window| window.identity.clone())
    }

    pub(crate) fn forget(&self, label: &str) {
        self.windows.lock().unwrap().remove(label);
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare(
        &self,
        label: &str,
        occupancy: String,
        reading: last_window::Reading,
        exit: Option<chan_server::NativeTerminalClaim>,
        page: Option<crate::serve::PageReading>,
        document_edit_revision: Option<u64>,
        doc: DocSnapshot,
        hide_consequence: HideClassification,
    ) -> Decision {
        let native_window = self.identity(label);
        let decision = Decision {
            id: uuid::Uuid::new_v4().to_string(),
            last_shown: reading.others_shown == 0,
            other_sessions: reading.live.saturating_sub(reading.own),
            terminal_exit: exit.is_some(),
            close_redirects_to_host: label.starts_with("control-terminal-"),
            hide_consequence,
        };
        let pending = Pending {
            decision: decision.clone(),
            native_window,
            occupancy,
            reading,
            exit,
            page,
            document_edit_revision,
            doc,
        };
        if let Some(window) = self.windows.lock().unwrap().get_mut(label) {
            window.pending = Some(pending);
        }
        decision
    }

    fn take(&self, label: &str, id: &str) -> Option<Pending> {
        let mut windows = self.windows.lock().unwrap();
        let window = windows.get_mut(label)?;
        let pending = window.pending.as_ref()?;
        if pending.decision.id != id || pending.native_window != window.identity {
            return None;
        }
        window.pending.take()
    }
}

pub(crate) fn eligible_terminal(record: &chan_server::WindowRecord) -> bool {
    record.kind == chan_server::WindowKind::Terminal
        && record.origin.is_native()
        && !record.control
        && record.tmux.is_none()
        && !record.hidden
}

fn pending_exit(state: &AppState, label: &str) -> Option<chan_server::NativeTerminalClaim> {
    let claim = if let Some(id) = label.strip_prefix("local::") {
        state.embedded()?.native_terminal_claim(id)?
    } else {
        state
            .devserver_feed
            .record_for_native_label(label)?
            .1
            .native_terminal?
    };
    (claim.pending.is_some()
        && !claim.kept
        && claim.native_window == state.native_closes.identity(label))
    .then_some(claim)
}

fn doc_snapshot(state: &AppState, label: &str) -> DocSnapshot {
    let Some(snap) = state.close_preflight.registry.snapshot_window(label) else {
        return DocSnapshot::default();
    };
    DocSnapshot {
        identity: Some((snap.native_incarnation, snap.started_gen)),
        support: Some(snap.support),
    }
}

fn try_claim_single_close(
    state: &AppState,
    label: &str,
) -> Result<crate::close_preflight::WindowClaimGuard, String> {
    if state.is_shutdown_admission_sealed() {
        return Err("chan-desktop is shutting down".to_string());
    }
    let snapshot = state.close_preflight.registry.snapshot_window(label);
    let (native_incarnation, started_gen, document_id) = match snapshot {
        Some(snap) => {
            let doc_id = match snap.support {
                crate::close_preflight::DocumentSupport::Registered { document_id, .. } => {
                    Some(document_id)
                }
                _ => None,
            };
            (snap.native_incarnation, snap.started_gen, doc_id)
        }
        None => (0, 0, None),
    };
    // Strict lock order: `shutdown -> window_claims`.
    let shutdown = state
        .close_preflight
        .shutdown
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    if !shutdown.can_claim_non_quit() {
        return Err("chan-desktop is already quitting".to_string());
    }
    state.close_preflight.claims.claim_single(
        label.to_string(),
        crate::close_preflight::WindowClaim {
            op_id: uuid::Uuid::new_v4(),
            kind: crate::close_preflight::ClaimKind::SingleClose,
            native_incarnation,
            document_id,
            started_gen,
            invalidation: crate::close_preflight::ClaimInvalidation::Active,
        },
    )
}

fn verify_close_claim_available(state: &AppState, label: &str) -> Result<(), String> {
    let guard = try_claim_single_close(state, label)?;
    drop(guard);
    Ok(())
}

/// Every window a native close of `label` takes with it, `label` first: a
/// control terminal's close tears down its devserver, so its live windows
/// close too. Any other window closes alone.
fn closing_set<V: PreflightPageHost>(host: &V, state: &AppState, label: &str) -> Vec<String> {
    let mut closing = vec![label.to_string()];
    if let Some(devserver_id) = label.strip_prefix("control-terminal-") {
        let windows = host.list_window_labels();
        closing.extend(
            crate::live_labels_for_devservers_among(&windows, state, &[devserver_id.to_string()])
                .into_iter()
                .filter(|sibling| sibling != label),
        );
    }
    closing
}

/// The reading for closing `label` together with the rest of `closing`, or
/// `None` once `label` itself no longer counts as shown. Windows that close
/// with `label` do not count as staying open.
fn closing_reading(
    gate: &last_window::LastWindowState,
    state: &AppState,
    shown: &[String],
    buried: &std::collections::HashSet<String>,
    closing: &[String],
    base: last_window::Reading,
) -> Option<last_window::Reading> {
    let label = closing.first()?;
    let single = gate.reading_for(shown, buried, label, base.live, base.own)?;
    if closing.len() == 1 {
        return Some(single);
    }
    let (live, own) = last_window::close_set_sessions(state, closing);
    gate.reading_for_set(shown, buried, closing, live, own)
}

fn read_close_with_gate<V: NativeCloseView>(
    host: &V,
    state: &AppState,
    label: &str,
) -> Option<last_window::Reading> {
    // Read native visibility before locking `last_window_gate` so macOS
    // `app_is_hidden` never hops to the main thread while the gate is held.
    let shown = host.shown_windows(state);
    let base = last_window::read_close(&shown, state, label)?;
    let buried = last_window::put_away(state);
    let closing = closing_set(host, state, label);
    let gate = state
        .last_window_gate
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    closing_reading(&gate, state, &shown, &buried, &closing, base)
}

/// Atomically verify `pending` against live visibility, `last_window_gate`,
/// terminal exit claims, document identity, and edit revision, and reserve
/// `label` with every window its close takes along under
/// `state.last_window_gate` when `close` is true.
///
/// Runs on the main thread in production so macOS `app_is_hidden` executes
/// synchronously while `last_window_gate` is held. Returns `None` when stale,
/// including when a sibling close already reserved the other shown window.
fn reserve_close_if_current_on<V: NativeCloseView>(
    host: &V,
    state: &AppState,
    label: &str,
    pending: &Pending,
    occupancy: &str,
    close: bool,
    document_edit_revision: Option<u64>,
) -> Option<Option<last_window::CloseSetReservation>> {
    let base = last_window::read_close(&host.shown_windows(state), state, label);
    let current_exit = pending_exit(state, label);
    let current_doc = doc_snapshot(state, label);
    let closing = closing_set(host, state, label);

    let mut gate = state
        .last_window_gate
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let buried = last_window::put_away(state);
    let shown = host.shown_windows(state);
    let current_reading =
        base.and_then(|reading| closing_reading(&gate, state, &shown, &buried, &closing, reading));
    if !pending.current(
        occupancy,
        current_reading,
        current_exit.as_ref(),
        document_edit_revision,
        &current_doc,
    ) {
        return None;
    }
    if close {
        // The whole set, so from this answer on no other gesture counts a
        // window this close takes along as one that stays shown.
        let entries = closing
            .into_iter()
            .map(|closing_label| {
                let token = gate.reserve_closing(&closing_label);
                (closing_label, token)
            })
            .collect();
        drop(gate);
        Some(Some(last_window::CloseSetReservation::new(
            Arc::clone(&state.last_window_gate),
            entries,
        )))
    } else {
        Some(None)
    }
}

#[cfg(test)]
fn reserve_close_if_current<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    label: &str,
    pending: &Pending,
    occupancy: &str,
    close: bool,
    document_edit_revision: Option<u64>,
) -> Option<Option<last_window::CloseSetReservation>> {
    reserve_close_if_current_on(
        &TauriReloadHost::new(app.clone()),
        state,
        label,
        pending,
        occupancy,
        close,
        document_edit_revision,
    )
}

pub(crate) fn prepare_with_revision(
    app: &AppHandle,
    label: &str,
    occupancy: String,
    terminal_exit: bool,
    document_edit_revision: Option<u64>,
) -> Result<Option<Decision>, String> {
    prepare_inner(
        app,
        label,
        occupancy,
        terminal_exit,
        None,
        document_edit_revision,
    )
}

fn prepare_with_page<R: tauri::Runtime>(
    app: &AppHandle<R>,
    label: &str,
    occupancy: String,
    terminal_exit: bool,
    page: Option<crate::serve::PageReading>,
) -> Result<Option<Decision>, String> {
    prepare_inner(app, label, occupancy, terminal_exit, page, None)
}

fn prepare_inner<R: tauri::Runtime>(
    app: &AppHandle<R>,
    label: &str,
    occupancy: String,
    terminal_exit: bool,
    page: Option<crate::serve::PageReading>,
    document_edit_revision: Option<u64>,
) -> Result<Option<Decision>, String> {
    let state = Arc::clone(app.state::<Arc<AppState>>().inner());
    prepare_on(
        &TauriReloadHost::new(app.clone()),
        &state,
        label,
        occupancy,
        terminal_exit,
        page,
        document_edit_revision,
    )
}

/// Prepare a close decision for `label` against `host`'s windows. Main thread
/// only: the reading takes native visibility.
pub(crate) fn prepare_on<V: NativeCloseView>(
    host: &V,
    state: &AppState,
    label: &str,
    occupancy: String,
    terminal_exit: bool,
    page: Option<crate::serve::PageReading>,
    document_edit_revision: Option<u64>,
) -> Result<Option<Decision>, String> {
    // The separate terminal application keeps its process-owned lifecycle.
    if !crate::serve::is_workspace_webview_label(label) && !label.starts_with("control-terminal-") {
        return Ok(None);
    }
    if state.close_preflight.is_draining_or_exiting() || state.is_shutdown_admission_sealed() {
        return Ok(None);
    }
    verify_close_claim_available(state, label)?;
    let doc = doc_snapshot(state, label);
    if !label.starts_with("control-terminal-") && doc.is_blocked_support() {
        return Err("window close-preflight state is conflicted or inert".to_string());
    }
    let reading = read_close_with_gate(host, state, label)
        .ok_or_else(|| "the native window is no longer shown".to_string())?;
    let exit = if terminal_exit {
        let Some(exit) = pending_exit(state, label) else {
            return Ok(None);
        };
        Some(exit)
    } else {
        None
    };
    let last_tmux = crate::last_shown_tmux_connection_for_window(host, state, label).is_some();
    let hide_consequence = crate::hide_classification(state, label, last_tmux);
    Ok(Some(state.native_closes.prepare(
        label,
        occupancy,
        reading,
        exit,
        page,
        document_edit_revision,
        doc,
        hide_consequence,
    )))
}

/// The page's answer to a close decision.
pub(crate) struct CloseAnswer {
    pub(crate) decision: String,
    pub(crate) occupancy: String,
    pub(crate) close: bool,
    pub(crate) moved: Option<MovedTerminal>,
    pub(crate) document_edit_revision: Option<u64>,
    pub(crate) finalize: Option<LocalFinalizeArgs>,
}

pub(crate) async fn answer<R: NativeCloseRuntime>(
    app: AppHandle<R>,
    window: WebviewWindow<R>,
    id: &str,
    occupancy: &str,
    close: bool,
    moved: Option<MovedTerminal>,
) -> Result<Answer, String> {
    answer_window(
        app,
        window,
        CloseAnswer {
            decision: id.to_owned(),
            occupancy: occupancy.to_owned(),
            close,
            moved,
            document_edit_revision: None,
            finalize: None,
        },
    )
    .await
}

pub(crate) async fn answer_window<R: NativeCloseRuntime>(
    app: AppHandle<R>,
    window: WebviewWindow<R>,
    answer: CloseAnswer,
) -> Result<Answer, String> {
    let state = Arc::clone(app.state::<Arc<AppState>>().inner());
    let label = window.label().to_owned();
    answer_on(&TauriReloadHost::new(app), &state, &label, answer).await
}

/// What the admission turn of a close answer verified and reserved.
struct CloseAdmission {
    reservation: Option<last_window::CloseSetReservation>,
    control_guard: Option<crate::ControlTerminalReapGuard>,
    proved: Option<ProvedPage>,
    legacy_check: Option<LegacyCommitCheck>,
}

/// The registered page a finalized answer may freeze, and its reply budget.
struct ProvedPage {
    native_incarnation: u64,
    started_gen: u64,
    finalize_timeout: Duration,
}

/// The exact owning remote connection, feed snapshot, watcher view, and
/// window record captured on the commit main-thread turn for a remote close.
pub(crate) struct BoundRemoteClose {
    pub(crate) devserver_id: String,
    pub(crate) record: chan_server::WindowRecord,
    pub(crate) snapshot: Arc<Mutex<crate::window_watcher_wiring::DevserverWindowSnapshot>>,
    pub(crate) conn_gen: Option<u64>,
    pub(crate) watcher_view: Option<Arc<crate::window_watcher::WatcherViewState>>,
    pub(crate) exit: Option<chan_server::NativeTerminalClaim>,
}

/// The commit-turn verification state for a close that carried no `finalize`
/// proof. Revalidated on the main thread before any irreversible step runs so
/// replacement windows, changed document support, navigated connecting screens,
/// or shifted last-window consequences turn stale instead of closing the wrong
/// surface.
#[derive(Clone)]
struct LegacyCommitCheck {
    label: String,
    op_id: uuid::Uuid,
    expected_doc: DocSnapshot,
    expected_target: ExpectedNativeTarget,
    expected_claimed: Vec<(String, u64, u64)>,
    pending: Pending,
    occupancy: String,
    document_edit_revision: Option<u64>,
    own_reservation_entries: Vec<(String, u64)>,
    deadline: Instant,
}

impl LegacyCommitCheck {
    fn holds<H: NativeCloseHost>(&self, host: &H, state: &AppState) -> bool {
        if gate_now() >= self.deadline {
            return false;
        }
        if crate::verify_native_target_on_main(
            host,
            state,
            &self.label,
            Some(self.op_id),
            self.expected_target,
            &self.expected_claimed,
        )
        .is_err()
        {
            return false;
        }
        if state.native_closes.current_identity(&self.label).as_deref()
            != Some(self.pending.native_window.as_str())
        {
            return false;
        }
        if self.pending.page == Some(crate::serve::PageReading::Connecting) {
            if let Some(page) = host.page_reading(&self.label) {
                if page != crate::serve::PageReading::Connecting {
                    return false;
                }
            }
        }
        let current_doc = doc_snapshot(state, &self.label);
        if current_doc != self.expected_doc
            || (!self.pending.decision.close_redirects_to_host && current_doc.is_blocked_support())
        {
            return false;
        }
        let shown = host.shown_windows(state);
        let base = last_window::read_close(&shown, state, &self.label);
        let current_exit = pending_exit(state, &self.label);
        let closing = closing_set(host, state, &self.label);
        let buried = last_window::put_away(state);
        let gate = state
            .last_window_gate
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let current_reading = base.and_then(|reading| {
            let single = gate.reading_for_set_excluding_reservation(
                &shown,
                &buried,
                std::slice::from_ref(&self.label),
                &self.own_reservation_entries,
                reading.live,
                reading.own,
            )?;
            if closing.len() == 1 {
                Some(single)
            } else {
                let (live, own) = last_window::close_set_sessions(state, &closing);
                gate.reading_for_set_excluding_reservation(
                    &shown,
                    &buried,
                    &closing,
                    &self.own_reservation_entries,
                    live,
                    own,
                )
            }
        });
        self.pending.current(
            &self.occupancy,
            current_reading,
            current_exit.as_ref(),
            self.document_edit_revision,
            &current_doc,
        )
    }
}

/// The irreversible step a close's commit turn took, or why it took none.
/// `kept` is the barrier of a close that keeps edits on this device, which
/// latched its promise in that turn.
enum CloseCommit {
    /// The exact terminal exit closed its local window.
    ExitClosed {
        kept: Option<KeptCopies>,
    },
    /// The window's own close ran.
    WindowClosed {
        kept: Option<KeptCopies>,
    },
    /// The owning remote close is next; the turn passed every check.
    Remote {
        bound: Box<BoundRemoteClose>,
        kept: Option<KeptCopies>,
        expected_doc: DocSnapshot,
        expected_native_window: String,
        op_id: uuid::Uuid,
        expected_target: ExpectedNativeTarget,
        expected_claimed: Vec<(String, u64, u64)>,
    },
    Refused(Result<Answer, String>),
}

/// How a committed close takes its native surface down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SurfaceClose {
    /// Destroy it at once.
    Destroy,
    /// Ask it to close, so its webview flushes the copies the close kept on
    /// this device before it goes.
    Graceful,
}

/// What a window's own close did in its commit turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowCloseOutcome {
    /// The close cannot be taken back, also when its surface then stayed up.
    Committed,
    /// The window's owner no longer lists it, so nothing was recorded, and
    /// its surface stayed up: the close has to be asked again.
    NotCommitted,
}

/// The wait for the surface of a close that kept edits on this device.
pub(crate) type KeptCopies = close_preflight::DestroyBarrierRegistration;

/// Whether a finalized close or burial promised its page that edits stay on
/// this device. A clean one names no protected tab and has no copy to flush.
pub(crate) fn keeps_copies(finalize: &LocalFinalizeArgs) -> bool {
    finalize.intent == FinalizeIntent::KeepOnDevice
        && !finalize.expected_protected_tab_lifetime_ids.is_empty()
}

/// Main thread only, in a commit turn right before its irreversible step.
/// Latch the keep promise, so every later quit waits for the webview's
/// storage to reach disk, and start watching for `label`'s surface to go.
pub(crate) fn promise_kept_copies(state: &AppState, label: &str) -> KeptCopies {
    state.close_preflight.webview2.note_keep_promised();
    state
        .close_preflight
        .register_destroy_barrier(vec![label.to_string()])
}

/// Main thread only. Ask `label`'s surface to close after a close that kept
/// copies committed, and destroy it when it cannot be asked. Refuses to touch
/// a replacement window whose identity no longer matches `barrier`.
pub(crate) fn close_kept_surface<D: PreflightPageHost>(
    host: &D,
    state: &AppState,
    label: &str,
    barrier: &close_preflight::DestroyBarrier,
) {
    let current_identity = state
        .close_preflight
        .registry
        .snapshot_window(label)
        .map(|snap| (snap.native_incarnation, snap.started_gen));
    if !host.window_exists(label) && current_identity.is_none() {
        barrier.mark_destroyed(label);
        return;
    }
    if !barrier.is_pending_matching(label, current_identity) {
        return;
    }
    if !host.window_exists(label) {
        barrier.mark_destroyed(label);
        return;
    }
    // The close-requested handler lets a marked window go without asking.
    state.close_preflight.mark_unprevented_close(label);
    if host.close_window_graceful(label).is_err() {
        state.close_preflight.take_unprevented_close(label);
        destroy_committed(host, label);
    }
}

enum RemoteSettlement {
    SettledOriginal { should_quit: bool },
    OriginalAlreadyGone { should_quit: bool },
    Replaced,
}

/// Whether the bound remote connection generation, live feed snapshot, and
/// watcher ownership across `bound.devserver_id` and `bound.record.library_id`
/// are still current.
fn remote_owner_matches(state: &AppState, bound: &BoundRemoteClose) -> bool {
    if !state
        .devserver_feed
        .snapshot_is_current(&bound.devserver_id, &bound.snapshot)
    {
        return false;
    }
    if state
        .devservers
        .get_with_gen(&bound.devserver_id)
        .map(|(_, g)| g)
        != bound.conn_gen
    {
        return false;
    }
    let library_id =
        (!bound.record.library_id.is_empty()).then_some(bound.record.library_id.as_str());
    if let Some(expected_view) = bound.watcher_view.as_ref() {
        if crate::window_watcher_wiring::watcher_replaced_for_library(
            state,
            expected_view,
            library_id,
        ) {
            return false;
        }
        state
            .devserver_watcher_views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&bound.devserver_id)
            .is_some_and(|cur| Arc::ptr_eq(cur, expected_view))
    } else {
        let library_owners = library_id
            .map(|lib| state.devserver_feed.devserver_ids_for_library(lib))
            .unwrap_or_default();
        let views = state
            .devserver_watcher_views
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        !views.contains_key(&bound.devserver_id)
            && !library_owners.iter().any(|id| views.contains_key(id))
    }
}

/// Main thread only. Bury the committed label on its exact watcher view and
/// record the landed delete ONLY if the bound connection generation, feed
/// snapshot, and watcher ownership are still current.
fn bury_and_record_landed_if_owner_matches(state: &AppState, bound: &BoundRemoteClose) {
    if !remote_owner_matches(state, bound) {
        return;
    }
    // Bury before recording the landed close: feed settlement removes pending
    // deletes before publishing its new snapshot. The current view must still
    // suppress its old snapshot after that removal, including during shutdown.
    let label = crate::window_watcher::native_label(&bound.record);
    if let Some(view) = bound.watcher_view.as_ref() {
        view.bury(&label);
    }
    state
        .pending_window_deletes
        .record_landed(&bound.devserver_id, &bound.record);
}

/// Main thread only. Settle a `RemoteClose::Committed` outcome against the
/// live window state so a replacement or in-place adopted window built while
/// HTTP was in flight is never buried, closed, destroyed, or quit over.
#[allow(clippy::too_many_arguments)]
fn settle_committed_remote_close_on_main<H: NativeCloseHost>(
    host: &H,
    state: &Arc<AppState>,
    label: &str,
    bound: &BoundRemoteClose,
    expected_doc: &DocSnapshot,
    expected_native_window: &str,
    op_id: uuid::Uuid,
    expected_target: ExpectedNativeTarget,
    expected_claimed: &[(String, u64, u64)],
    prepared: Option<&PreparedTarget>,
    kept_barrier: Option<&close_preflight::DestroyBarrier>,
    last_shown: bool,
) -> RemoteSettlement {
    if !remote_owner_matches(state, bound) {
        return RemoteSettlement::Replaced;
    }

    let window_present = host.window_exists(label);
    let current_doc = doc_snapshot(state, label);
    let current_native_window = state.native_closes.current_identity(label);

    if !window_present && current_doc.identity.is_none() {
        bury_and_record_landed_if_owner_matches(state, bound);
        if let Some(barrier) = kept_barrier {
            barrier.mark_destroyed(label);
        }
        let should_quit = last_shown && host.shown_windows(state).is_empty();
        return RemoteSettlement::OriginalAlreadyGone { should_quit };
    }

    let original_matches = window_present
        && current_native_window.as_deref() == Some(expected_native_window)
        && current_doc == *expected_doc
        && crate::verify_native_target_on_main(
            host,
            state,
            label,
            Some(op_id),
            expected_target,
            expected_claimed,
        )
        .is_ok();

    if !original_matches {
        return RemoteSettlement::Replaced;
    }

    if let Some(p) = prepared {
        state.close_preflight.registry.settle_inert(p);
    }
    match kept_barrier {
        Some(barrier) => {
            close_kept_surface(host, state, label, barrier);
            bury_and_record_landed_if_owner_matches(state, bound);
        }
        None => {
            bury_and_record_landed_if_owner_matches(state, bound);
            destroy_committed(host, label);
        }
    }
    let other_shown = host.shown_windows(state).iter().any(|w| w != label);
    let should_quit = last_shown && !other_shown;
    RemoteSettlement::SettledOriginal { should_quit }
}

/// Answer a close decision for `label` on `host`. A finalized Close runs the
/// local gate first: claim, verify and reserve, then freeze the page (and
/// discard its copies for a Discard), and only then the irreversible step, in
/// a main-thread turn that checks the page's proof and identity once more.
pub(crate) async fn answer_on<H: NativeCloseHost>(
    host: &H,
    state: &Arc<AppState>,
    label: &str,
    answer: CloseAnswer,
) -> Result<Answer, String> {
    let admission_deadline = gate_now() + host_commit_lease();
    let CloseAnswer {
        decision,
        occupancy,
        close,
        moved,
        document_edit_revision,
        finalize,
    } = answer;
    let Some(pending) = state.native_closes.take(label, &decision) else {
        return Ok(Answer::Stale);
    };
    // Keep removes nothing, so it never freezes the page.
    let finalize = finalize.filter(|_| close);
    // A control terminal's Close belongs to the host's aggregate preflight; no
    // local proof stands in for it.
    if finalize.is_some() && pending.decision.close_redirects_to_host {
        return Ok(Answer::Stale);
    }

    // Share exclusive `WindowClaim` with Quit, Disconnect, and bridge window
    // ops when committing a close so two paths cannot race on one surface.
    let mut window_claim = if close {
        let Ok(claim) = try_claim_single_close(state, label) else {
            return Ok(Answer::Stale);
        };
        Some(claim)
    } else {
        if state.close_preflight.is_draining_or_exiting() {
            return Ok(Answer::Stale);
        }
        None
    };

    // Both Keep and Close belong to the page and actual native reading that
    // asked. A new shell, replacement surface, hide, sibling close reservation,
    // edit revision change, or changed consequence needs a new decision, never
    // a reused Close and Quit answer.
    let claim_op_id = window_claim.as_ref().map(|claim| claim.op_id());
    let admission = {
        let host_main = host.clone();
        let state_main = Arc::clone(state);
        let label_main = label.to_owned();
        let pending_main = pending.clone();
        let finalize_main = finalize.clone();
        let occupancy_main = occupancy.clone();
        host.on_main(move || {
            if close && gate_now() >= admission_deadline {
                return None;
            }
            let reservation = reserve_close_if_current_on(
                &host_main,
                &state_main,
                &label_main,
                &pending_main,
                &occupancy_main,
                close,
                document_edit_revision,
            )?;
            let proved = match finalize_main.as_ref() {
                Some(finalize) => {
                    let (native_incarnation, started_gen) =
                        pending_main.proves(document_edit_revision, finalize)?;
                    Some(ProvedPage {
                        native_incarnation,
                        started_gen,
                        finalize_timeout: finalize_timeout_on(&host_main, &label_main),
                    })
                }
                None => None,
            };
            let legacy_check = if close && proved.is_none() {
                let op_id = claim_op_id?;
                let expected_doc = doc_snapshot(&state_main, &label_main);
                let (native_incarnation, started_gen) = expected_doc.identity.unwrap_or((0, 0));
                let own_reservation_entries = reservation
                    .as_ref()
                    .map(|res| res.entries().to_vec())
                    .unwrap_or_default();
                Some(LegacyCommitCheck {
                    label: label_main.clone(),
                    op_id,
                    expected_doc,
                    expected_target: ExpectedNativeTarget::Present {
                        native_incarnation,
                        started_gen,
                    },
                    expected_claimed: vec![(label_main.clone(), native_incarnation, started_gen)],
                    pending: pending_main.clone(),
                    occupancy: occupancy_main,
                    document_edit_revision,
                    own_reservation_entries,
                    deadline: admission_deadline,
                })
            } else {
                None
            };
            // Bound in the turn that verified the window's identity, so the
            // teardown reaps the run that window belongs to.
            let control_guard = label_main
                .strip_prefix("control-terminal-")
                .map(|id| crate::native_control_reap_guard(&state_main, id, &label_main));
            Some(CloseAdmission {
                reservation,
                control_guard,
                proved,
                legacy_check,
            })
        })
        .await?
    };
    let Some(CloseAdmission {
        mut reservation,
        control_guard,
        proved,
        legacy_check,
    }) = admission
    else {
        return Ok(Answer::Stale);
    };
    let last_shown = pending.decision.last_shown;

    if !close {
        return answer_keep(state, label, pending.exit).await;
    }

    // An owner can destroy the surface while its asynchronous teardown is
    // still running. Hold Tauri's implicit exit until cleanup finishes; an
    // explicit app quit still follows its existing confirmed shutdown path.
    let mut closing = last_shown.then(|| state.native_closes.hold_exit());

    if let (Some(devserver_id), Some(guard)) =
        (label.strip_prefix("control-terminal-"), control_guard)
    {
        // A control terminal close runs the guarded devserver teardown across
        // itself and its devserver siblings. Release the single-window claim
        // first so the batch claim does not self-conflict; the closing set's
        // reservation passes to the teardown, which keeps it until the
        // windows are destroyed or the close is abandoned.
        drop(window_claim.take());
        let reservation = reservation
            .take()
            .ok_or("the control window close holds no reservation")?;
        host.close_control_window(state, devserver_id.to_string(), reservation, guard)
            .await?;
        if last_shown {
            host.quit_after_close();
        }
        return Ok(Answer::Closed);
    }

    let op_id = window_claim
        .as_ref()
        .map(|claim| claim.op_id())
        .ok_or("the close holds no window claim")?;
    let frozen = match (finalize.as_ref(), proved) {
        (Some(finalize), Some(proved)) => {
            let target = LocalGateTarget {
                label,
                op_id,
                decision_id: &pending.decision.id,
                native_incarnation: proved.native_incarnation,
                started_gen: proved.started_gen,
            };
            let Some(frozen) = freeze_for_local_gate(
                host,
                state,
                target,
                finalize,
                proved.finalize_timeout,
                admission_deadline,
            )
            .await
            else {
                return Ok(Answer::Stale);
            };
            Some(frozen)
        }
        // The admission turn proves the page of every proof request it
        // admits, so one without its page must not close unfrozen.
        (Some(_), None) => {
            return Err("the close's proof request was admitted without its page".to_string());
        }
        (None, _) => None,
    };
    let keeps = finalize.as_ref().is_some_and(keeps_copies);

    if pending.exit.is_none() {
        if let Some(moved) = moved {
            if let Err(error) = prepare_move_close(state, label, &moved).await {
                if let Some(frozen) = frozen {
                    frozen.restore().await;
                }
                return Err(error);
            }
        }
    }
    if frozen.is_none() && gate_now() >= admission_deadline {
        return Ok(Answer::Stale);
    }

    let commit = {
        let check = frozen.as_ref().map(FrozenPage::commit_check);
        let host_main = host.clone();
        let state_main = Arc::clone(state);
        let label_main = label.to_owned();
        let exit = pending.exit.clone();
        let expected_native_window = pending.native_window.clone();
        let page = pending.page.unwrap_or(crate::serve::PageReading::Other);
        host.on_main(move || {
            let holds = match check.as_ref() {
                Some(check) => check.holds(&host_main, &state_main),
                None => legacy_check
                    .as_ref()
                    .is_some_and(|legacy| legacy.holds(&host_main, &state_main)),
            };
            if !holds {
                return CloseCommit::Refused(Ok(Answer::Stale));
            }
            if let Some(check) = check.as_ref() {
                check.announce(&host_main);
            }
            commit_close_on_main(
                &host_main,
                &state_main,
                &label_main,
                exit,
                page,
                last_shown,
                keeps,
                op_id,
                expected_native_window,
            )
        })
        .await
        .unwrap_or_else(|error| CloseCommit::Refused(Err(error)))
    };

    let (release_for_quit, kept, mut should_quit) = match commit {
        CloseCommit::Refused(answer) => {
            if let Some(frozen) = frozen {
                frozen.restore().await;
            }
            return answer;
        }
        CloseCommit::ExitClosed { kept } => {
            committed(frozen, state);
            (true, kept, last_shown)
        }
        CloseCommit::WindowClosed { kept } => {
            committed(frozen, state);
            (false, kept, last_shown)
        }
        CloseCommit::Remote {
            bound,
            kept,
            expected_doc,
            expected_native_window,
            op_id,
            expected_target,
            expected_claimed,
        } => {
            let expected_identity = expected_doc.identity;
            let frozen_identity = frozen.as_ref().map(|f| {
                (
                    f.check.prepared.native_incarnation,
                    f.check.prepared.started_gen,
                )
            });
            // Settlement takes ownership of the binding on the main thread.
            let bound_id = bound.devserver_id.clone();
            let release_for_retry = |kept| {
                release_kept_barrier_and_wake_watchers(state, label, kept, Some(bound_id.as_str()));
            };
            match host.remote_close(state, &bound).await {
                RemoteClose::Committed => {
                    let prepared_for_settle = frozen.as_ref().map(|f| f.check.prepared.clone());
                    let host_settle = host.clone();
                    let state_settle = Arc::clone(state);
                    let label_settle = label.to_owned();
                    let kept_barrier = kept
                        .as_ref()
                        .map(close_preflight::DestroyBarrierRegistration::barrier_arc);
                    let settlement = host
                        .on_main(move || {
                            settle_committed_remote_close_on_main(
                                &host_settle,
                                &state_settle,
                                &label_settle,
                                &bound,
                                &expected_doc,
                                &expected_native_window,
                                op_id,
                                expected_target,
                                &expected_claimed,
                                prepared_for_settle.as_ref(),
                                kept_barrier.as_deref(),
                                last_shown,
                            )
                        })
                        .await;
                    match settlement {
                        Ok(RemoteSettlement::SettledOriginal { should_quit }) => {
                            committed(frozen, state);
                            (true, kept, should_quit)
                        }
                        Ok(RemoteSettlement::OriginalAlreadyGone { should_quit }) => {
                            committed(frozen, state);
                            drop(reservation.take());
                            drop(kept);
                            drop(window_claim.take());
                            if should_quit {
                                if let Some(hold) = closing.take() {
                                    hold.release_for_quit();
                                }
                                host.quit_after_close();
                            }
                            return Ok(Answer::Closed);
                        }
                        Ok(RemoteSettlement::Replaced) => {
                            committed(frozen, state);
                            record_kept_inert_surface_if_needed(
                                state,
                                label,
                                kept.as_ref(),
                                frozen_identity,
                                expected_identity,
                            );
                            drop(reservation.take());
                            release_for_retry(kept);
                            drop(window_claim.take());
                            return Ok(Answer::Closed);
                        }
                        Err(error) => {
                            committed(frozen, state);
                            record_kept_inert_surface_if_needed(
                                state,
                                label,
                                kept.as_ref(),
                                frozen_identity,
                                expected_identity,
                            );
                            tracing::warn!(
                                window = %label,
                                %error,
                                "scheduling post-remote-close settlement failed"
                            );
                            drop(reservation.take());
                            release_for_retry(kept);
                            drop(window_claim.take());
                            return Ok(Answer::Closed);
                        }
                    }
                }
                RemoteClose::NotApplied => {
                    if let Some(frozen) = frozen {
                        frozen.restore().await;
                    }
                    drop(reservation.take());
                    release_for_retry(kept);
                    return Ok(Answer::Stale);
                }
                RemoteClose::Unsent(error) => {
                    if let Some(frozen) = frozen {
                        frozen.restore().await;
                    }
                    drop(reservation.take());
                    release_for_retry(kept);
                    return Err(error);
                }
                RemoteClose::Ambiguous(error) => {
                    // The owner may already have closed the window, so the page
                    // keeps its freeze and no destroy or quit follows: the inert
                    // page keeps its own copy and download recovery.
                    committed(frozen, state);
                    record_kept_inert_surface_if_needed(
                        state,
                        label,
                        kept.as_ref(),
                        frozen_identity,
                        expected_identity,
                    );
                    tracing::warn!(window = %label, %error, "the owning close left but its outcome is unknown");
                    drop(reservation.take());
                    release_for_retry(kept);
                    drop(window_claim.take());
                    return Ok(Answer::Indeterminate);
                }
            }
        }
    };

    if let Some(reservation) = reservation.as_mut() {
        reservation.commit_awaiting_destroy();
    }
    if let Some(kept) = kept {
        // The claim stays held until the surface is gone, so no other close
        // or quit takes it down while its webview still flushes.
        crate::await_destroy_barrier_with_fallback(
            host,
            state,
            &kept,
            std::slice::from_ref(&label.to_owned()),
        )
        .await;
        if should_quit {
            let host_recheck = host.clone();
            let state_recheck = Arc::clone(state);
            should_quit = host
                .on_main(move || host_recheck.shown_windows(&state_recheck).is_empty())
                .await
                .unwrap_or(false);
        }
    }
    drop(window_claim.take());
    if should_quit {
        if release_for_quit {
            if let Some(hold) = closing.take() {
                hold.release_for_quit();
            }
        }
        host.quit_after_close();
    }
    Ok(Answer::Closed)
}

/// Keep for a close decision: answer a pending terminal exit's keep, or
/// nothing at all.
async fn answer_keep(
    state: &Arc<AppState>,
    label: &str,
    exit: Option<chan_server::NativeTerminalClaim>,
) -> Result<Answer, String> {
    let Some(exit) = exit else {
        return Ok(Answer::Kept);
    };
    let applied = if let Some(window_id) = label.strip_prefix("local::") {
        state
            .embedded()
            .ok_or("local library unavailable")?
            .answer_native_terminal_exit(window_id, &exit, true)?
    } else {
        let (devserver_id, record) = state
            .devserver_feed
            .record_for_native_label(label)
            .ok_or("window owner changed")?;
        let snapshot = state.devserver_feed.native_terminal_snapshot(&record)?;
        let conn = state
            .devservers
            .get(&devserver_id)
            .ok_or("window owner disconnected")?;
        let applied =
            crate::devserver::answer_native_terminal_exit(&conn, &record, &exit, true).await?;
        if applied {
            let mut kept = exit.clone();
            kept.kept = true;
            // The server accepted Keep for this exact exit. A new feed
            // incarnation still wins if it arrived while HTTP answered.
            state
                .devserver_feed
                .set_native_terminal(&snapshot, &record, Some(kept))?;
        }
        applied
    };
    Ok(if applied { Answer::Kept } else { Answer::Stale })
}

/// Detach the terminal a cross-window move took out of `label` before the
/// window closes.
async fn prepare_move_close(
    state: &AppState,
    label: &str,
    moved: &MovedTerminal,
) -> Result<(), String> {
    if let Some(window_id) = label.strip_prefix("local::") {
        state
            .embedded()
            .ok_or("local library unavailable")?
            .prepare_window_move_close(window_id, moved.session.as_deref())?;
    } else if let Some((devserver_id, record)) = state.devserver_feed.record_for_native_label(label)
    {
        let conn = state
            .devservers
            .get(&devserver_id)
            .ok_or("window owner disconnected")?;
        crate::devserver::prepare_window_move_close(&conn, &record, moved.session.as_deref())
            .await?;
    }
    Ok(())
}

/// Main thread only, in the turn that passed the commit checks: take the
/// close's irreversible step, or hand back the remote close that is. A close
/// that `keeps` edits on this device latches that promise right before the
/// step and asks its surface to close instead of destroying it.
#[allow(clippy::too_many_arguments)]
fn commit_close_on_main<H: NativeCloseHost>(
    host: &H,
    state: &Arc<AppState>,
    label: &str,
    exit: Option<chan_server::NativeTerminalClaim>,
    page: crate::serve::PageReading,
    last_shown: bool,
    keeps: bool,
    op_id: uuid::Uuid,
    expected_native_window: String,
) -> CloseCommit {
    let build_remote_commit = |exit: Option<chan_server::NativeTerminalClaim>| {
        let Some((devserver_id, snapshot, record)) = state
            .devserver_feed
            .record_and_snapshot_for_native_label(label)
        else {
            return CloseCommit::Refused(Err("window owner changed".to_string()));
        };
        let conn_gen = state.devservers.get_with_gen(&devserver_id).map(|(_, g)| g);
        let watcher_view = state
            .devserver_watcher_views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&devserver_id)
            .cloned();
        let expected_doc = doc_snapshot(state, label);
        let (native_incarnation, started_gen) = expected_doc.identity.unwrap_or((0, 0));
        CloseCommit::Remote {
            bound: Box::new(BoundRemoteClose {
                devserver_id,
                record,
                snapshot,
                conn_gen,
                watcher_view,
                exit,
            }),
            kept: keeps.then(|| promise_kept_copies(state, label)),
            expected_doc,
            expected_native_window: expected_native_window.clone(),
            op_id,
            expected_target: ExpectedNativeTarget::Present {
                native_incarnation,
                started_gen,
            },
            expected_claimed: vec![(label.to_string(), native_incarnation, started_gen)],
        }
    };
    if let Some(exit) = exit {
        if let Some(window_id) = label.strip_prefix("local::") {
            let Some(embedded) = state.embedded() else {
                return CloseCommit::Refused(Err("local library unavailable".to_string()));
            };
            let kept = keeps.then(|| promise_kept_copies(state, label));
            return match embedded.answer_native_terminal_exit(window_id, &exit, false) {
                Ok(true) => {
                    // The owner already removed the exact row. Its feed also
                    // closes this surface; close it here so a missed frame
                    // cannot delay it.
                    match kept.as_ref() {
                        Some(kept) => close_kept_surface(host, state, label, kept.barrier()),
                        None => destroy_committed(host, label),
                    }
                    CloseCommit::ExitClosed { kept }
                }
                Ok(false) => CloseCommit::Refused(Ok(Answer::Stale)),
                Err(error) => CloseCommit::Refused(Err(error)),
            };
        }
        return build_remote_commit(Some(exit));
    }
    // The final shown remote surface cannot rely on a process-local retry
    // surviving quit. Complete its owning DELETE before normal shutdown.
    if last_shown && label.starts_with("lib-") && page == crate::serve::PageReading::Other {
        return build_remote_commit(None);
    }
    // Admission is complete. Registry/blob cleanup remains with its existing
    // local owner or the remote pending-delete path.
    let kept = keeps.then(|| promise_kept_copies(state, label));
    let surface = if kept.is_some() {
        SurfaceClose::Graceful
    } else {
        SurfaceClose::Destroy
    };
    match host.commit_window_close(state, label, page, surface) {
        Ok(WindowCloseOutcome::Committed) => CloseCommit::WindowClosed { kept },
        Ok(WindowCloseOutcome::NotCommitted) => CloseCommit::Refused(Ok(Answer::Stale)),
        Err(error) => CloseCommit::Refused(Err(error)),
    }
}

/// Destroy `label` after its close already committed. A failure leaves a
/// surface the owner's feed still closes, never a window that survived.
fn destroy_committed<D: PreflightPageHost>(host: &D, label: &str) {
    if let Err(error) = host.destroy_window(label) {
        tracing::warn!(window = %label, %error, "a committed close could not destroy its window");
    }
}

fn committed<D: PreflightPageHost>(frozen: Option<FrozenPage<D>>, state: &AppState) {
    if let Some(frozen) = frozen {
        frozen.committed(state);
    }
}

fn record_kept_inert_surface_if_needed(
    state: &AppState,
    label: &str,
    kept: Option<&KeptCopies>,
    frozen_identity: Option<(u64, u64)>,
    expected_identity: Option<(u64, u64)>,
) {
    if kept.is_none() {
        return;
    }
    if let Some((native_incarnation, started_gen)) = frozen_identity.or(expected_identity) {
        state
            .close_preflight
            .record_kept_inert_surface(label, native_incarnation, started_gen);
    }
}

fn release_kept_barrier_and_wake_watchers(
    state: &AppState,
    label: &str,
    kept: Option<KeptCopies>,
    bound_id: Option<&str>,
) {
    let Some(kept) = kept else {
        return;
    };
    // The feed can lose the record before the DELETE reply. A watcher that
    // yielded to the barrier needs another pass, even after a change of owner.
    drop(kept);
    let mut owners = label
        .split_once("::")
        .map(|(library_id, _)| state.devserver_feed.devserver_ids_for_library(library_id))
        .unwrap_or_default();
    if let Some(id) = bound_id.filter(|&id| !owners.iter().any(|owner| owner == id)) {
        owners.push(id.to_owned());
    }
    crate::wake_watcher_views_for_devservers(state, &owners);
}

/// The finalize reply budget for `label`'s visibility. Main thread only.
fn finalize_timeout_on<D: PreflightPageHost>(host: &D, label: &str) -> Duration {
    host.probe_window(label)
        .map(|probe| {
            close_preflight::finalize_timeout_for_visibility(
                probe.visible,
                probe.focused,
                probe.minimized,
            )
        })
        .unwrap_or(close_preflight::FINALIZE_TIMEOUT_BACKGROUND)
}

#[cfg(test)]
tokio::task_local! {
    static TEST_GATE_CLOCK: TestGateClock;
}

/// A clock a test moves ahead of the real one, so a lease or commit window
/// of a local gate runs out at a chosen turn without the test waiting.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct TestGateClock(Arc<std::sync::atomic::AtomicU64>);

#[cfg(test)]
impl TestGateClock {
    pub(crate) fn advance(&self, by: Duration) {
        let millis = u64::try_from(by.as_millis()).expect("a test advance fits u64");
        self.0
            .fetch_add(millis, std::sync::atomic::Ordering::SeqCst);
    }

    /// Run `fut` with the local gate reading this clock.
    pub(crate) async fn scope<F: Future>(&self, fut: F) -> F::Output {
        TEST_GATE_CLOCK.scope(self.clone(), fut).await
    }
}

/// The instant a local gate reads its leases and commit windows against.
pub(crate) fn gate_now() -> Instant {
    #[cfg(test)]
    if let Ok(ahead) =
        TEST_GATE_CLOCK.try_with(|clock| clock.0.load(std::sync::atomic::Ordering::SeqCst))
    {
        return Instant::now() + Duration::from_millis(ahead);
    }
    Instant::now()
}

/// The native admission and commit lease of a local close gate, which ends a
/// second before the page's own freeze lease.
pub(crate) fn host_commit_lease() -> Duration {
    Duration::from_millis(close_preflight::HOST_COMMIT_LEASE_MS)
}

/// The window, claim and decision a local gate freezes a page for.
pub(crate) struct LocalGateTarget<'a> {
    pub(crate) label: &'a str,
    pub(crate) op_id: uuid::Uuid,
    pub(crate) decision_id: &'a str,
    pub(crate) native_incarnation: u64,
    pub(crate) started_gen: u64,
}

/// A page a local gate froze with its short lease disarmed: restored on drop
/// unless its close committed.
pub(crate) struct FrozenPage<D: PreflightPageHost> {
    guard: crate::PreparedRestoreGuard<D>,
    check: CommitCheck,
}

impl<D: PreflightPageHost> FrozenPage<D> {
    pub(crate) fn commit_check(&self) -> CommitCheck {
        self.check.clone()
    }

    /// Send the page its `resume_and_restore` and wait until it is dispatched.
    pub(crate) async fn restore(mut self) {
        self.guard.restore_now().await;
    }

    /// The close committed or became indeterminate: disarm abort restore and
    /// mark the exact navigation inert so later close, reload, disconnect, or
    /// quit gestures never deadlock trying to freeze it again.
    pub(crate) fn committed(mut self, state: &AppState) {
        self.guard.disarm();
        state
            .close_preflight
            .registry
            .settle_inert(&self.check.prepared);
    }
}

/// The checks a local gate's commit turn runs on the main thread right
/// before its irreversible step.
#[derive(Clone)]
pub(crate) struct CommitCheck {
    prepared: PreparedTarget,
    op_id: uuid::Uuid,
    backstop_commit_deadline: Option<Instant>,
}

impl CommitCheck {
    /// Main thread only. Whether the page's proof still holds within its
    /// commit window and the window is still the one claimed and proved.
    pub(crate) fn holds<D: PreflightPageHost>(&self, host: &D, state: &AppState) -> bool {
        if close_preflight::verify_commit_gate(
            std::slice::from_ref(&self.prepared),
            false,
            None,
            self.backstop_commit_deadline,
            gate_now(),
        )
        .is_err()
        {
            return false;
        }
        let prepared = &self.prepared;
        crate::verify_native_target_on_main(
            host,
            state,
            &prepared.label,
            Some(self.op_id),
            ExpectedNativeTarget::Present {
                native_incarnation: prepared.native_incarnation,
                started_gen: prepared.started_gen,
            },
            &[(
                prepared.label.clone(),
                prepared.native_incarnation,
                prepared.started_gen,
            )],
        )
        .is_ok()
    }

    /// Main thread only, in the commit turn: the informational commit point.
    pub(crate) fn announce<D: PreflightPageHost>(&self, host: &D) {
        crate::emit_commit_point_on_main(host, std::slice::from_ref(&self.prepared));
    }
}

/// Freeze the page a local gate admitted, then for a Discard with verified
/// targets remove its copies, and return the frozen page once its reply
/// proves the short lease disarmed. `None` when the gate refused: the page,
/// if it was asked to freeze, has been sent its restore.
pub(crate) async fn freeze_for_local_gate<D: PreflightPageHost>(
    host: &D,
    state: &Arc<AppState>,
    target: LocalGateTarget<'_>,
    finalize: &LocalFinalizeArgs,
    finalize_timeout: Duration,
    admission_deadline: Instant,
) -> Option<FrozenPage<D>> {
    let LocalGateTarget {
        label,
        op_id,
        decision_id,
        native_incarnation,
        started_gen,
    } = target;
    if gate_now() >= admission_deadline {
        return None;
    }
    let intent = finalize.intent;
    let disarm_in_freeze = intent == FinalizeIntent::KeepOnDevice;
    let operation_id = op_id.to_string();
    let freeze_detail = close_preflight::ClosePreflightFinalizeDetail::freeze_and_verify(
        operation_id.clone(),
        String::new(),
        decision_id.to_string(),
        finalize.document_id.clone(),
        intent,
        disarm_in_freeze,
        finalize.expected_document_edit_revision,
        finalize.expected_protected_tab_lifetime_ids.clone(),
        finalize.targets.clone(),
    );
    let mut earliest_disarm_sent = None;
    let freeze_sent = gate_now();
    close_preflight::record_backstop_send(&mut earliest_disarm_sent, &freeze_detail, freeze_sent);
    let host_commit_deadline = freeze_sent + host_commit_lease();

    // Recorded before the freeze goes out, so any failure from here on sends
    // the page its restore.
    let mut guard = crate::PreparedRestoreGuard::new(host.clone());
    let mut prepared = PreparedTarget {
        label: label.to_string(),
        native_incarnation,
        started_gen,
        operation_id: operation_id.clone(),
        document_id: finalize.document_id.clone(),
        intent,
        short_lease_disarmed: false,
        status: FinalizeStatus::Error,
        verified_targets: Vec::new(),
        needs_abort_restore: true,
    };
    guard.record(prepared.clone());

    let reply = close_preflight::run_window_finalize(
        &state.close_preflight.registry,
        label,
        native_incarnation,
        started_gen,
        freeze_detail,
        finalize_timeout,
        |detail| host.dispatch_finalize_event(label, detail),
    )
    .await;
    let Ok(reply) = reply else {
        guard.restore_now().await;
        return None;
    };
    let PrepareStepOutcome::Frozen {
        short_lease_disarmed,
        verified_targets,
        ..
    } = close_preflight::classify_prepare_reply(intent, disarm_in_freeze, reply)
    else {
        guard.restore_now().await;
        return None;
    };
    prepared.status = FinalizeStatus::FrozenOk;
    prepared.short_lease_disarmed = short_lease_disarmed;
    prepared.verified_targets = verified_targets;

    // Only a Discard with verified targets has copies to remove. An empty
    // Discard must already have disarmed its short lease, or the proof check
    // below refuses it.
    if intent == FinalizeIntent::Discard && !prepared.verified_targets.is_empty() {
        let mut caller_retired = None;
        let Ok(lease_deadline) = crate::renew_single_lease_if_needed(
            host,
            state,
            &prepared,
            finalize_timeout,
            host_commit_deadline,
            earliest_disarm_sent,
            None,
            &mut caller_retired,
        )
        .await
        else {
            // The renewal already sent the page its restore.
            guard.disarm();
            return None;
        };
        let dispatched = {
            let host_main = host.clone();
            let state_main = Arc::clone(state);
            let target = prepared.clone();
            let expected_rev = finalize.expected_document_edit_revision;
            host.on_main(move || {
                dispatch_local_discard_on_main(
                    &host_main,
                    &state_main,
                    &target,
                    op_id,
                    expected_rev,
                    lease_deadline,
                    finalize_timeout,
                    earliest_disarm_sent,
                )
            })
            .await
            .ok()
            .flatten()
        };
        let Some((mut waiter, discard_detail, discard_sent, discard_timeout)) = dispatched else {
            guard.restore_now().await;
            return None;
        };
        close_preflight::record_backstop_send(
            &mut earliest_disarm_sent,
            &discard_detail,
            discard_sent,
        );
        let reply = close_preflight::await_finalize_reply(&mut waiter, discard_timeout).await;
        let Ok(reply) = reply else {
            guard.restore_now().await;
            return None;
        };
        let PrepareStepOutcome::Discarded {
            short_lease_disarmed,
            verified_targets,
        } = close_preflight::classify_discard_reply(reply)
        else {
            guard.restore_now().await;
            return None;
        };
        prepared.status = FinalizeStatus::DiscardedOk;
        prepared.short_lease_disarmed = short_lease_disarmed;
        prepared.verified_targets = verified_targets;
    }

    let check = CommitCheck {
        prepared,
        op_id,
        backstop_commit_deadline: earliest_disarm_sent
            .map(close_preflight::backstop_commit_deadline_from),
    };
    if close_preflight::verify_commit_gate(
        std::slice::from_ref(&check.prepared),
        false,
        None,
        check.backstop_commit_deadline,
        gate_now(),
    )
    .is_err()
    {
        guard.restore_now().await;
        return None;
    }
    Some(FrozenPage { guard, check })
}

type DispatchedDiscard = (
    close_preflight::FinalizeWaiterHandle,
    close_preflight::ClosePreflightFinalizeDetail,
    Instant,
    Duration,
);

/// Main thread only: with the claimed window unchanged and enough of the
/// page's short lease left for the round trip, send `commit_discard` in this
/// same turn.
#[allow(clippy::too_many_arguments)]
fn dispatch_local_discard_on_main<D: PreflightPageHost>(
    host: &D,
    state: &AppState,
    target: &PreparedTarget,
    op_id: uuid::Uuid,
    expected_rev: u64,
    lease_deadline: Instant,
    finalize_timeout: Duration,
    earliest_disarm_sent: Option<Instant>,
) -> Option<DispatchedDiscard> {
    crate::verify_native_target_on_main(
        host,
        state,
        &target.label,
        Some(op_id),
        ExpectedNativeTarget::Present {
            native_incarnation: target.native_incarnation,
            started_gen: target.started_gen,
        },
        &[(
            target.label.clone(),
            target.native_incarnation,
            target.started_gen,
        )],
    )
    .ok()?;
    let discard_sent = gate_now();
    if close_preflight::needs_lease_renewal(lease_deadline, finalize_timeout, discard_sent) {
        return None;
    }
    let discard_timeout = close_preflight::clamp_timeout_to_deadline(
        finalize_timeout,
        earliest_disarm_sent.map(close_preflight::backstop_commit_deadline_from),
        discard_sent,
    );
    if discard_timeout.is_zero() {
        return None;
    }
    let waiter = state.close_preflight.registry.begin_finalize_waiter(
        &target.label,
        target.native_incarnation,
        target.started_gen,
        target.operation_id.clone(),
        target.document_id.clone(),
    );
    let detail = close_preflight::ClosePreflightFinalizeDetail::commit_discard(
        target.operation_id.clone(),
        waiter.request_id.clone(),
        target.document_id.clone(),
        expected_rev,
        target.verified_targets.clone(),
    );
    host.dispatch_finalize_event(&target.label, &detail).ok()?;
    Some((waiter, detail, discard_sent, discard_timeout))
}

/// A close decision the close-confirm overlay's Hide consumed, so it admits
/// at most one hide.
pub(crate) struct HideTicket {
    pending: Pending,
}

impl HideTicket {
    pub(crate) fn decision_id(&self) -> &str {
        &self.pending.decision.id
    }

    pub(crate) fn hide_consequence(&self) -> HideClassification {
        self.pending.decision.hide_consequence
    }
}

/// Consume the close decision `id` prepared for `label`, as a Close answer
/// does.
pub(crate) fn take_hide_ticket(state: &AppState, label: &str, id: &str) -> Option<HideTicket> {
    state
        .native_closes
        .take(label, id)
        .map(|pending| HideTicket { pending })
}

/// What a burial Hide's gate verified and reserved on the main thread.
pub(crate) struct HideAdmission {
    pub(crate) reservation: last_window::CloseReservation,
    pub(crate) finalize_timeout: Duration,
    pub(crate) native_incarnation: u64,
    pub(crate) started_gen: u64,
}

/// Why a burial Hide's gate admitted nothing.
pub(crate) enum HideRefusal {
    /// The decision no longer matches the window or the proof asked for.
    Stale,
    /// The last shown window guard's sentence.
    Refused(String),
}

/// Main thread only. Verify `ticket` against the window as it is now, as a
/// Close answer verifies its decision, then reserve the hide.
pub(crate) fn admit_hide<V: NativeCloseView + DesktopActionHost>(
    host: &V,
    state: &AppState,
    label: &str,
    ticket: &HideTicket,
    occupancy: &str,
    document_edit_revision: Option<u64>,
) -> Result<last_window::CloseReservation, HideRefusal> {
    // The decision's reading counts a close, so it is checked as one; the
    // hide reserves under its own gesture after.
    reserve_close_if_current_on(
        host,
        state,
        label,
        &ticket.pending,
        occupancy,
        false,
        document_edit_revision,
    )
    .ok_or(HideRefusal::Stale)?;
    let (_, reservation) = host
        .last_window_reserve(state, label, last_window::Gesture::Hide)
        .map_err(HideRefusal::Refused)?;
    Ok(reservation)
}

/// Main thread only. [`admit_hide`] for a burial that freezes its page: also
/// that `finalize` asks for proof of the document and revision the decision
/// was read against.
pub(crate) fn admit_gated_hide<V: NativeCloseView + DesktopActionHost>(
    host: &V,
    state: &AppState,
    label: &str,
    ticket: &HideTicket,
    occupancy: &str,
    document_edit_revision: Option<u64>,
    finalize: &LocalFinalizeArgs,
) -> Result<HideAdmission, HideRefusal> {
    let (native_incarnation, started_gen) = ticket
        .pending
        .proves(document_edit_revision, finalize)
        .ok_or(HideRefusal::Stale)?;
    let reservation = admit_hide(
        host,
        state,
        label,
        ticket,
        occupancy,
        document_edit_revision,
    )?;
    Ok(HideAdmission {
        reservation,
        finalize_timeout: finalize_timeout_on(host, label),
        native_incarnation,
        started_gen,
    })
}

/// What a commit turn makes of a window's own close.
fn window_close_outcome(
    label: &str,
    step: crate::WindowCloseStep,
) -> Result<WindowCloseOutcome, String> {
    match (step.committed, step.surface) {
        (_, Ok(())) => Ok(WindowCloseOutcome::Committed),
        // What the close recorded cannot be taken back, so a surface that
        // stayed up is its owner's feed's to close, never a window kept.
        (true, Err(error)) => {
            tracing::warn!(window = %label, %error, "a closed window's surface could not be taken down");
            Ok(WindowCloseOutcome::Committed)
        }
        (false, Err(error)) if label.starts_with("lib-") => {
            tracing::warn!(window = %label, %error, "a devserver window absent from its feed stayed open");
            Ok(WindowCloseOutcome::NotCommitted)
        }
        (false, Err(error)) => Err(error),
    }
}

/// How an owning remote close request ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemoteClose {
    /// The owner applied the close.
    Committed,
    /// The owner answered that this exact terminal exit is no longer pending.
    NotApplied,
    /// The request never left: no owner connection, no client or session to
    /// send it with, or a connection that was never made.
    Unsent(String),
    /// The request left and its answer failed or never came: the owner may
    /// have closed the window. An owner's refusal carries no type that tells
    /// it from a lost reply, so it reads the same.
    Ambiguous(String),
}

async fn send_remote_close_http(
    conn: &crate::devserver::DevserverConn,
    record: &chan_server::WindowRecord,
    exit: Option<&chan_server::NativeTerminalClaim>,
) -> RemoteClose {
    let sent = match exit {
        Some(exit) => {
            crate::devserver::answer_native_terminal_exit_sent(conn, record, exit, false).await
        }
        None => crate::devserver::discard_library_window_sent(conn, &record.window_id)
            .await
            .map(|()| true),
    };
    match sent {
        Err(RequestError::Unsent(error)) => RemoteClose::Unsent(error),
        Err(RequestError::Sent(error)) => RemoteClose::Ambiguous(error),
        Ok(false) => RemoteClose::NotApplied,
        Ok(true) => RemoteClose::Committed,
    }
}

/// Send the bound remote close HTTP request ONLY if the exact connection
/// generation, live feed snapshot, and watcher ownership captured on the
/// commit turn are still current. Does not bury or record landed deletes off
/// the main thread.
pub(crate) async fn send_remote_close_bound(
    state: &AppState,
    bound: &BoundRemoteClose,
) -> RemoteClose {
    let Some(expected_gen) = bound.conn_gen else {
        return RemoteClose::Unsent("window owner disconnected".to_string());
    };
    let Some((conn, cur_gen)) = state.devservers.get_with_gen(&bound.devserver_id) else {
        return RemoteClose::Unsent("window owner disconnected".to_string());
    };
    if cur_gen != expected_gen || !remote_owner_matches(state, bound) {
        return RemoteClose::Unsent("window owner changed".to_string());
    }
    send_remote_close_http(&conn, &bound.record, bound.exit.as_ref()).await
}

#[cfg(test)]
pub(crate) async fn close_remote_window_outcome(
    state: &AppState,
    devserver_id: &str,
    record: &chan_server::WindowRecord,
    exit: Option<&chan_server::NativeTerminalClaim>,
) -> RemoteClose {
    let Some(conn) = state.devservers.get(devserver_id) else {
        return RemoteClose::Unsent("window owner disconnected".to_string());
    };
    let outcome = send_remote_close_http(&conn, record, exit).await;
    if outcome != RemoteClose::Committed {
        return outcome;
    }
    // Bury before recording the landed close: feed settlement removes pending
    // deletes before publishing its new snapshot. The current view must still
    // suppress its old snapshot after that removal, including during shutdown.
    if let Some(view) = state
        .devserver_watcher_views
        .lock()
        .unwrap()
        .get(devserver_id)
    {
        view.bury(&crate::window_watcher::native_label(record));
    }
    state
        .pending_window_deletes
        .record_landed(devserver_id, record);
    RemoteClose::Committed
}

#[cfg(test)]
pub(super) async fn close_remote_window(
    state: &AppState,
    devserver_id: &str,
    record: &chan_server::WindowRecord,
    exit: Option<&chan_server::NativeTerminalClaim>,
) -> Result<bool, String> {
    match close_remote_window_outcome(state, devserver_id, record, exit).await {
        RemoteClose::Committed => Ok(true),
        RemoteClose::NotApplied => Ok(false),
        RemoteClose::Unsent(error) | RemoteClose::Ambiguous(error) => Err(error),
    }
}

/// The native window reads a close decision takes. Main thread only.
pub(crate) trait NativeCloseView: PreflightPageHost {
    /// The windows that count as shown: visible or minimized, or any while
    /// macOS hides the application, minus the ones the desktop put away.
    fn shown_windows(&self, state: &AppState) -> Vec<String>;

    /// Current page reading of `label` when this host exposes a webview URL.
    fn page_reading(&self, _label: &str) -> Option<crate::serve::PageReading> {
        None
    }
}

/// The steps that commit a close a native decision admitted.
pub(crate) trait NativeCloseHost: NativeCloseView {
    /// Main thread only. Close `label`, which is not a control terminal, with
    /// `page` deciding what its record keeps and `surface` how its surface is
    /// taken down. `Err` when nothing changed and the close failed.
    fn commit_window_close(
        &self,
        state: &Arc<AppState>,
        label: &str,
        page: crate::serve::PageReading,
        surface: SurfaceClose,
    ) -> Result<WindowCloseOutcome, String>;

    /// Send `bound`'s owning remote close: its DELETE, or the close answer
    /// to its pending terminal exit.
    fn remote_close(
        &self,
        state: &Arc<AppState>,
        bound: &BoundRemoteClose,
    ) -> impl Future<Output = RemoteClose> + Send;

    /// Run the guarded devserver teardown a confirmed control window close
    /// starts, over the closing set `reservation` holds.
    fn close_control_window(
        &self,
        state: &Arc<AppState>,
        devserver_id: String,
        reservation: last_window::CloseSetReservation,
        guard: crate::ControlTerminalReapGuard,
    ) -> impl Future<Output = Result<(), String>> + Send;

    /// Quit once chan's last shown window has closed.
    fn quit_after_close(&self);
}

impl NativeCloseView for tauri::AppHandle {
    fn shown_windows(&self, state: &AppState) -> Vec<String> {
        last_window::shown_windows(self, state)
    }

    fn page_reading(&self, label: &str) -> Option<crate::serve::PageReading> {
        Some(crate::serve::read_page(self, label))
    }
}

impl NativeCloseHost for tauri::AppHandle {
    fn commit_window_close(
        &self,
        state: &Arc<AppState>,
        label: &str,
        page: crate::serve::PageReading,
        surface: SurfaceClose,
    ) -> Result<WindowCloseOutcome, String> {
        TauriReloadHost::new(self.clone()).commit_window_close(state, label, page, surface)
    }

    fn remote_close(
        &self,
        state: &Arc<AppState>,
        bound: &BoundRemoteClose,
    ) -> impl Future<Output = RemoteClose> + Send {
        send_remote_close_bound(state, bound)
    }

    fn close_control_window(
        &self,
        state: &Arc<AppState>,
        devserver_id: String,
        reservation: last_window::CloseSetReservation,
        guard: crate::ControlTerminalReapGuard,
    ) -> impl Future<Output = Result<(), String>> + Send {
        let app = self.clone();
        let state = Arc::clone(state);
        async move {
            TauriReloadHost::new(app)
                .close_control_window(&state, devserver_id, reservation, guard)
                .await
        }
    }

    fn quit_after_close(&self) {
        tauri::Wry::quit_after_close(self);
    }
}

impl<R: tauri::Runtime> NativeCloseView for TauriReloadHost<R> {
    fn shown_windows(&self, state: &AppState) -> Vec<String> {
        last_window::shown_windows(self.app(), state)
    }

    fn page_reading(&self, label: &str) -> Option<crate::serve::PageReading> {
        Some(crate::serve::read_page(self.app(), label))
    }
}

impl<R: NativeCloseRuntime> NativeCloseHost for TauriReloadHost<R> {
    fn commit_window_close(
        &self,
        _state: &Arc<AppState>,
        label: &str,
        page: crate::serve::PageReading,
        surface: SurfaceClose,
    ) -> Result<WindowCloseOutcome, String> {
        let window = self
            .app()
            .get_webview_window(label)
            .ok_or_else(|| format!("window {label} is not open"))?;
        let step = crate::commit_window_close_now(self.app(), &window, Some(page), surface);
        window_close_outcome(label, step)
    }

    fn remote_close(
        &self,
        state: &Arc<AppState>,
        bound: &BoundRemoteClose,
    ) -> impl Future<Output = RemoteClose> + Send {
        send_remote_close_bound(state, bound)
    }

    fn close_control_window(
        &self,
        state: &Arc<AppState>,
        devserver_id: String,
        reservation: last_window::CloseSetReservation,
        guard: crate::ControlTerminalReapGuard,
    ) -> impl Future<Output = Result<(), String>> + Send {
        let desktop = R::desktop(self.app());
        let state = Arc::clone(state);
        async move {
            let desktop = desktop.ok_or("this runtime tears down no devserver")?;
            crate::close_control_window_natively(&desktop, &state, devserver_id, reservation, guard)
                .await
        }
    }

    fn quit_after_close(&self) {
        R::quit_after_close(self.app());
    }
}

/// A connecting/control/unread page has no SPA modal. The same native decision
/// is answered through a safe native dialog, with navigation checked again too.
pub(crate) fn request_without_page<R: NativeCloseRuntime>(
    app: &AppHandle<R>,
    label: &str,
    page: crate::serve::PageReading,
) {
    request_without_page_preserving(app, label, page, page);
}

/// Ask the native close question for `label` and close on `effective_page`,
/// the page reading that decides what the close keeps. `observed_page` is the
/// page read when the question was raised: a window that leaves it before the
/// answer closes nothing. A remote window whose SPA could not be asked closes
/// on a reading that keeps its record.
pub(crate) fn request_without_page_preserving<R: NativeCloseRuntime>(
    app: &AppHandle<R>,
    label: &str,
    observed_page: crate::serve::PageReading,
    effective_page: crate::serve::PageReading,
) {
    // Defense-in-depth: never silently close a non-control window whose page
    // declared or registered preflight support (or is conflicted/inert) off
    // the connecting screen. Route it through bounded host preflight instead.
    if !label.starts_with("control-terminal-")
        && effective_page != crate::serve::PageReading::Connecting
    {
        let state = Arc::clone(app.state::<Arc<AppState>>().inner());
        let support = state
            .close_preflight
            .registry
            .snapshot_window(label)
            .map(|snap| snap.support);
        if crate::serve::is_capable_or_unverified_support(support.as_ref()) {
            let preserve_remote_record = label.starts_with("lib-")
                && !matches!(
                    support,
                    Some(
                        close_preflight::DocumentSupport::SettledInert
                            | close_preflight::DocumentSupport::ConflictUnverified
                    )
                );
            if let Some(desktop) = R::desktop(app) {
                let label_owned = label.to_owned();
                tauri::async_runtime::spawn(async move {
                    if let Err(error) = crate::run_host_red_dot_close(
                        &desktop,
                        &state,
                        &label_owned,
                        preserve_remote_record,
                    )
                    .await
                    {
                        if error != "cancelled" {
                            tracing::warn!(
                                label = %label_owned,
                                %error,
                                "host red-dot close refused"
                            );
                        }
                    }
                });
            } else {
                tracing::warn!(
                    label = %label,
                    "refusing silent native close for capable or unverified page"
                );
            }
            return;
        }
    }
    let occupancy = format!("page:{effective_page:?}");
    let decision =
        match prepare_with_page(app, label, occupancy.clone(), false, Some(effective_page)) {
            Ok(Some(decision)) => decision,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, "native close preparation failed");
                R::show_close_error(app, &error);
                return;
            }
        };
    let app_answer = app.clone();
    let label = label.to_owned();
    let last = decision.last_shown;
    let other_sessions = decision.other_sessions;
    // Hold a single-window claim while the native last-window dialog is open so
    // Quit or Disconnect cannot stack a competing prompt; release right before
    // `answer` acquires its execution claim.
    let dialog_claim = if last {
        let state = app.state::<Arc<AppState>>();
        match try_claim_single_close(&state, &label) {
            Ok(claim) => Some(claim),
            Err(_) => return,
        }
    } else {
        None
    };
    let finish = move |close| {
        drop(dialog_claim);
        if crate::serve::read_page(&app_answer, &label) != observed_page {
            return;
        }
        let Some(window) = app_answer.get_webview_window(&label) else {
            return;
        };
        tauri::async_runtime::spawn(async move {
            match answer(
                app_answer.clone(),
                window,
                &decision.id,
                &occupancy,
                close,
                None,
            )
            .await
            {
                // No page waits on this answer, so the user hears that the
                // window stayed open on an unconfirmed close.
                Ok(Answer::Indeterminate) => {
                    R::show_close_error(&app_answer, "its owner did not confirm the close");
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, "native close answer failed");
                    R::show_close_error(&app_answer, &error);
                }
            }
        });
    };
    if last {
        R::confirm_last_window_close(app, &format!(
            "This is chan's last shown window. Closing it quits chan and ends {other_sessions} other live terminal sessions owned by this app."
        ), finish);
    } else {
        finish(true);
    }
}

/// What a native close needs from its runtime beyond Tauri's own surface: the
/// desktop host that tears a control window's devserver down, the native
/// dialogs, and the quit after chan's last shown window closes. The rest of a
/// close is generic over the runtime, so tests run it on the mock runtime.
pub(crate) trait NativeCloseRuntime: tauri::Runtime {
    /// The host a control window's close tears its devserver down through.
    type Desktop: crate::preflight_driver::DesktopActionHost + NativeCloseHost;

    /// `app`'s desktop host, or `None` on a runtime that has none.
    fn desktop(app: &AppHandle<Self>) -> Option<Self::Desktop>;

    /// Ask whether to close chan's last shown window, which quits chan, and
    /// hand the answer to `on_result`.
    fn confirm_last_window_close(
        app: &AppHandle<Self>,
        message: &str,
        on_result: impl FnOnce(bool) + Send + 'static,
    );

    /// Tell the user that a native close failed.
    fn show_close_error(app: &AppHandle<Self>, error: &str);

    /// Quit once chan's last shown window has closed.
    fn quit_after_close(app: &AppHandle<Self>);
}

impl NativeCloseRuntime for tauri::Wry {
    type Desktop = AppHandle;

    fn desktop(app: &AppHandle) -> Option<AppHandle> {
        Some(app.clone())
    }

    fn confirm_last_window_close(
        app: &AppHandle,
        message: &str,
        on_result: impl FnOnce(bool) + Send + 'static,
    ) {
        crate::native_dialog::close_window(app, message, on_result);
    }

    fn show_close_error(app: &AppHandle, error: &str) {
        use tauri_plugin_dialog::DialogExt;
        app.dialog()
            .message(format!(
                "Window could not be closed: {error}. Try again when its owner is available."
            ))
            .title("Close Window")
            .show(|_| {});
    }

    fn quit_after_close(app: &AppHandle) {
        crate::request_last_window_quit_after_close(app);
    }
}

/// The mock runtime has no dialogs, no desktop host and no process to quit,
/// so a test whose close would need one fails loudly instead of passing.
#[cfg(test)]
impl NativeCloseRuntime for tauri::test::MockRuntime {
    type Desktop = crate::preflight_driver::test_driver::ScriptedDesktopDriver;

    fn desktop(_app: &AppHandle<Self>) -> Option<Self::Desktop> {
        None
    }

    fn confirm_last_window_close(
        _app: &AppHandle<Self>,
        message: &str,
        _on_result: impl FnOnce(bool) + Send + 'static,
    ) {
        panic!("the mock runtime has no dialog to ask: {message}");
    }

    fn show_close_error(_app: &AppHandle<Self>, error: &str) {
        panic!("a native close failed: {error}");
    }

    fn quit_after_close(_app: &AppHandle<Self>) {
        panic!("the mock runtime has no process to quit");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(others_shown: usize, live: usize, own: usize) -> last_window::Reading {
        last_window::Reading {
            others_shown,
            live,
            own,
        }
    }

    #[test]
    fn close_answers_cross_the_wire_as_bare_strings() {
        for (answer, wire) in [
            (Answer::Closed, "closed"),
            (Answer::Kept, "kept"),
            (Answer::Stale, "stale"),
            (Answer::Indeterminate, "indeterminate"),
        ] {
            assert_eq!(
                serde_json::to_value(&answer).unwrap(),
                serde_json::json!(wire)
            );
        }
    }

    #[test]
    fn a_window_close_commits_unless_it_recorded_nothing_and_its_surface_stayed() {
        let step = |committed, surface: Result<(), &str>| crate::WindowCloseStep {
            committed,
            surface: surface.map_err(str::to_string),
        };
        for label in ["lib-r::w-1", "local::w-1"] {
            for committed in [true, false] {
                assert_eq!(
                    window_close_outcome(label, step(committed, Ok(()))),
                    Ok(WindowCloseOutcome::Committed),
                    "{label}, committed: {committed}"
                );
            }
        }
        // A buried record or a queued delete stands whatever its surface did.
        assert_eq!(
            window_close_outcome("lib-r::w-1", step(true, Err("destroy failed"))),
            Ok(WindowCloseOutcome::Committed)
        );
        // A devserver window its feed no longer lists recorded nothing: with
        // its surface still up the close did not happen.
        assert_eq!(
            window_close_outcome("lib-r::w-1", step(false, Err("destroy failed"))),
            Ok(WindowCloseOutcome::NotCommitted)
        );
        assert_eq!(
            window_close_outcome("local::w-1", step(false, Err("destroy failed"))),
            Err("destroy failed".to_string())
        );
    }

    #[test]
    fn native_close_questions_include_zero_and_only_count_other_process_owned_sessions() {
        let closes = NativeCloses::default();
        let zero = closes.prepare(
            "local::w",
            "empty".into(),
            reading(0, 0, 0),
            None,
            None,
            None,
            DocSnapshot::default(),
            HideClassification::Departing,
        );
        assert!(zero.last_shown);
        assert_eq!(zero.other_sessions, 0);
        let hidden = closes.prepare(
            "local::w",
            "empty".into(),
            reading(0, 5, 2),
            None,
            None,
            None,
            DocSnapshot::default(),
            HideClassification::Departing,
        );
        assert!(hidden.last_shown);
        assert_eq!(hidden.other_sessions, 3);
        assert!(
            !closes
                .prepare(
                    "local::w",
                    "empty".into(),
                    reading(1, 5, 2),
                    None,
                    None,
                    None,
                    DocSnapshot::default(),
                    HideClassification::Departing,
                )
                .last_shown
        );
    }

    #[test]
    fn native_close_preserves_the_connecting_page_disposition() {
        let closes = NativeCloses::default();
        for others in [0, 1] {
            let decision = closes.prepare(
                "lib-owner::w",
                "page:Connecting".into(),
                reading(others, 0, 0),
                None,
                Some(crate::serve::PageReading::Connecting),
                None,
                DocSnapshot::default(),
                HideClassification::Departing,
            );
            let pending = closes.take("lib-owner::w", &decision.id).unwrap();
            assert_eq!(pending.page, Some(crate::serve::PageReading::Connecting));
        }
        let source = include_str!("native_close.rs")
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .unwrap();
        assert!(source.contains(
            "match prepare_with_page(app, label, occupancy.clone(), false, Some(effective_page))"
        ));
        assert!(source.contains("request_without_page_preserving(app, label, page, page);"));
        assert!(source
            .contains("crate::commit_window_close_now(self.app(), &window, Some(page), surface)"));
        assert!(
            source.contains("&& page == crate::serve::PageReading::Other"),
            "only a live page may discard its remote row before quitting"
        );
    }

    #[test]
    fn native_close_answers_are_once_only_and_do_not_survive_supersession_or_rebuild() {
        let closes = NativeCloses::default();
        let first = closes.prepare(
            "local::w",
            "pane-a".into(),
            reading(0, 0, 0),
            None,
            None,
            None,
            DocSnapshot::default(),
            HideClassification::Departing,
        );
        let second = closes.prepare(
            "local::w",
            "pane-b".into(),
            reading(0, 0, 0),
            None,
            None,
            None,
            DocSnapshot::default(),
            HideClassification::Departing,
        );
        assert!(closes.take("local::w", &first.id).is_none());
        assert_eq!(
            closes.take("local::w", &second.id).unwrap().occupancy,
            "pane-b"
        );
        assert!(closes.take("local::w", &second.id).is_none());
        let old = closes.prepare(
            "local::w",
            "pane-b".into(),
            reading(0, 0, 0),
            None,
            None,
            None,
            DocSnapshot::default(),
            HideClassification::Departing,
        );
        let identity = closes.identity("local::w");
        closes.forget("local::w");
        assert_ne!(closes.identity("local::w"), identity);
        assert!(closes.take("local::w", &old.id).is_none());
    }

    #[test]
    fn native_close_both_answers_require_current_occupancy_visibility_count_and_exit() {
        let closes = NativeCloses::default();
        let claim = chan_server::NativeTerminalClaim {
            native_window: closes.identity("local::w"),
            active: None,
            pending: Some(chan_server::NativeTerminalExit {
                session: "shell".into(),
                generation: 1,
            }),
            kept: false,
        };
        let doc = DocSnapshot {
            identity: Some((3, 1)),
            support: Some(close_preflight::DocumentSupport::Registered {
                document_id: "doc-1".into(),
                protocol_version: close_preflight::CLOSE_PREFLIGHT_PROTOCOL_VERSION,
            }),
        };
        let decision = closes.prepare(
            "local::w",
            "pane".into(),
            reading(0, 3, 0),
            Some(claim.clone()),
            None,
            Some(7),
            doc.clone(),
            HideClassification::Departing,
        );
        let pending = closes.take("local::w", &decision.id).unwrap();
        assert!(pending.current("pane", Some(reading(0, 3, 0)), Some(&claim), Some(7), &doc));
        assert!(!pending.current(
            "new pane",
            Some(reading(0, 3, 0)),
            Some(&claim),
            Some(7),
            &doc
        ));
        assert!(!pending.current("pane", None, Some(&claim), Some(7), &doc));
        for changed in [reading(1, 3, 0), reading(0, 4, 0), reading(0, 3, 1)] {
            assert!(!pending.current("pane", Some(changed), Some(&claim), Some(7), &doc));
        }
        assert!(!pending.current("pane", Some(reading(0, 3, 0)), None, Some(7), &doc));
        // Edit revision change, navigation generation change, document id
        // change, or conflicted/inert bridge support all mark the decision stale.
        assert!(!pending.current("pane", Some(reading(0, 3, 0)), Some(&claim), Some(8), &doc));
        assert!(!pending.current("pane", Some(reading(0, 3, 0)), Some(&claim), None, &doc));
        assert!(!pending.current(
            "pane",
            Some(reading(0, 3, 0)),
            Some(&claim),
            Some(7),
            &DocSnapshot {
                identity: Some((3, 2)),
                ..doc.clone()
            }
        ));
        assert!(!pending.current(
            "pane",
            Some(reading(0, 3, 0)),
            Some(&claim),
            Some(7),
            &DocSnapshot {
                support: Some(close_preflight::DocumentSupport::Registered {
                    document_id: "doc-2".into(),
                    protocol_version: close_preflight::CLOSE_PREFLIGHT_PROTOCOL_VERSION,
                }),
                ..doc.clone()
            }
        ));
        assert!(!pending.current(
            "pane",
            Some(reading(0, 3, 0)),
            Some(&claim),
            Some(7),
            &DocSnapshot {
                support: Some(close_preflight::DocumentSupport::ConflictUnverified),
                ..doc.clone()
            }
        ));
        assert!(!pending.current(
            "pane",
            Some(reading(0, 3, 0)),
            Some(&claim),
            Some(7),
            &DocSnapshot {
                support: Some(close_preflight::DocumentSupport::SettledInert),
                ..doc.clone()
            }
        ));
        // A control terminal redirects Close to host teardown, so conflicted
        // or inert support does not stall its close decision.
        let ctrl_decision = closes.prepare(
            "control-terminal-ds-1",
            "ctrl".into(),
            reading(1, 0, 0),
            None,
            None,
            None,
            DocSnapshot {
                identity: Some((4, 0)),
                support: Some(close_preflight::DocumentSupport::SettledInert),
            },
            HideClassification::HiddenLive,
        );
        let ctrl_pending = closes
            .take("control-terminal-ds-1", &ctrl_decision.id)
            .unwrap();
        assert!(ctrl_pending.decision.close_redirects_to_host);
        assert!(ctrl_pending.current(
            "ctrl",
            Some(reading(1, 0, 0)),
            None,
            None,
            &DocSnapshot {
                identity: Some((4, 0)),
                support: Some(close_preflight::DocumentSupport::SettledInert),
            },
        ));
        let mut next = claim.clone();
        next.pending.as_mut().unwrap().generation += 1;
        assert!(!pending.current("pane", Some(reading(0, 3, 0)), Some(&next), Some(7), &doc));
        next = claim.clone();
        next.native_window = "replacement native surface".into();
        assert!(!pending.current("pane", Some(reading(0, 3, 0)), Some(&next), Some(7), &doc));
        next = claim;
        next.kept = true;
        assert!(!pending.current("pane", Some(reading(0, 3, 0)), Some(&next), Some(7), &doc));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_native_close_and_bridge_close_serialize_under_last_window_gate() {
        let desk = last_window::tests::Desk::new().await;
        desk.window("local::w-a");
        desk.window("local::w-b");
        let handle = desk.app.handle();

        let decision_a = prepare_inner(handle, "local::w-a", "occ-a".into(), false, None, Some(1))
            .unwrap()
            .expect("decision for w-a");
        let decision_b = prepare_inner(handle, "local::w-b", "occ-b".into(), false, None, Some(2))
            .unwrap()
            .expect("decision for w-b");
        assert!(!decision_a.last_shown);
        assert!(!decision_b.last_shown);

        let pending_a = desk
            .state
            .native_closes
            .take("local::w-a", &decision_a.id)
            .expect("pending w-a");
        let pending_b = desk
            .state
            .native_closes
            .take("local::w-b", &decision_b.id)
            .expect("pending w-b");

        // First native close reserves w-a under `last_window_gate`.
        let mut res_a = reserve_close_if_current(
            handle,
            &desk.state,
            "local::w-a",
            &pending_a,
            "occ-a",
            true,
            Some(1),
        )
        .expect("first close is current")
        .expect("close returns a reservation");

        // Concurrent second native close sees w-a reserved so others_shown
        // dropped from 1 to 0, returning stale instead of closing both.
        assert!(
            reserve_close_if_current(
                handle,
                &desk.state,
                "local::w-b",
                &pending_b,
                "occ-b",
                true,
                Some(2),
            )
            .is_none(),
            "sibling native close must turn stale when the other shown window is reserved"
        );

        // Re-preparing w-b now observes `last_shown == true` so it routes to
        // the last-window quit confirmation.
        let refreshed_b = prepare_inner(handle, "local::w-b", "occ-b".into(), false, None, Some(2))
            .unwrap()
            .expect("refreshed decision for w-b");
        assert!(refreshed_b.last_shown);

        // Dropping an uncommitted reservation restores w-a; committing keeps
        // it reserved until `clear_label` on Destroyed.
        res_a.commit_awaiting_destroy();
        drop(res_a);
        assert!(desk
            .state
            .last_window_gate
            .lock()
            .unwrap()
            .pending_labels()
            .contains("local::w-a"));

        // Clear w-a (simulating Destroyed) and verify a sibling `cs window rm`
        // reservation via `last_window::reserve_window` also stales native close.
        desk.state
            .last_window_gate
            .lock()
            .unwrap()
            .clear_label("local::w-a");
        let fresh_b = prepare_inner(handle, "local::w-b", "occ-b".into(), false, None, Some(2))
            .unwrap()
            .expect("decision for w-b before bridge reserve");
        assert!(!fresh_b.last_shown);
        let pending_b2 = desk
            .state
            .native_closes
            .take("local::w-b", &fresh_b.id)
            .expect("pending w-b2");
        let (_reading, _bridge_guard) = last_window::reserve_window(
            handle,
            &desk.state,
            &desk.state.last_window_gate,
            "local::w-a",
            last_window::Gesture::Close,
        )
        .expect("bridge close reserves w-a");
        assert!(
            reserve_close_if_current(
                handle,
                &desk.state,
                "local::w-b",
                &pending_b2,
                "occ-b",
                true,
                Some(2),
            )
            .is_none(),
            "bridge reservation must stale concurrent native close on the sibling window"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_confirmed_control_close_counts_its_devserver_windows_as_closing_for_a_competing_hide(
    ) {
        let desk = last_window::tests::Desk::new().await;
        let control = "control-terminal-ds-set";
        let sibling = "lib-set::w-remote";
        let local = "local::w-stays";
        for label in [control, sibling, local] {
            desk.window(label);
        }
        // The control run keeps a live session, so a hide of the last shown
        // window would end it.
        let url = desk.control_terminal("ds-set").await;
        desk.embedded().spawn_terminal_for_tests(&url, None).await;
        desk.state
            .devserver_feed
            .seed_library_id("ds-set".into(), "lib-set".into());
        let handle = desk.app.handle();

        let decision = prepare_inner(handle, control, "occ".into(), false, None, None)
            .unwrap()
            .expect("decision for the control window");
        assert!(
            !decision.last_shown,
            "the local window stays shown beside the closing set"
        );
        let pending = desk
            .state
            .native_closes
            .take(control, &decision.id)
            .expect("pending control close");
        let reservation =
            reserve_close_if_current(handle, &desk.state, control, &pending, "occ", true, None)
                .expect("the confirmed close is current")
                .expect("the close reserves");

        // The devserver window closes with the control window, so the local
        // window is the last one staying shown and its hide is refused.
        let hide = last_window::reserve_window(
            handle,
            &desk.state,
            &desk.state.last_window_gate,
            local,
            last_window::Gesture::Hide,
        );
        assert!(
            hide.is_err(),
            "a hide counted the closing devserver window as staying shown"
        );

        // An abandoned close gives the windows back.
        drop(reservation);
        assert!(desk
            .state
            .last_window_gate
            .lock()
            .unwrap()
            .pending_labels()
            .is_empty());
        let (_, hidden) = last_window::reserve_window(
            handle,
            &desk.state,
            &desk.state.last_window_gate,
            local,
            last_window::Gesture::Hide,
        )
        .expect("with the close abandoned the hide goes ahead");
        drop(hidden);
        desk.embedded()
            .shutdown_all()
            .await
            .expect("shutdown embedded");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn native_close_respects_exclusive_window_claims_and_shutdown_seal() {
        let desk = last_window::tests::Desk::new().await;
        desk.window("local::w-claimed");
        let handle = desk.app.handle();

        let claim = desk
            .state
            .close_preflight
            .claims
            .claim_single(
                "local::w-claimed".to_string(),
                crate::close_preflight::WindowClaim {
                    op_id: uuid::Uuid::new_v4(),
                    kind: crate::close_preflight::ClaimKind::Disconnect,
                    native_incarnation: 0,
                    document_id: None,
                    started_gen: 0,
                    invalidation: crate::close_preflight::ClaimInvalidation::Active,
                },
            )
            .expect("disconnect claim");
        assert!(
            prepare_inner(handle, "local::w-claimed", "occ".into(), false, None, None).is_err(),
            "active disconnect claim must block native close preparation"
        );
        drop(claim);

        let prepared = prepare_inner(handle, "local::w-claimed", "occ".into(), false, None, None)
            .unwrap()
            .expect("unclaimed window prepares");
        assert!(prepared.last_shown);

        desk.state.close_preflight.seal_shutdown_admission();
        assert!(
            prepare_inner(handle, "local::w-claimed", "occ".into(), false, None, None)
                .unwrap()
                .is_none(),
            "sealed shutdown returns Ok(None) without erroring"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn decision_wire_reports_redirect_and_hide_consequence() {
        let desk = last_window::tests::Desk::new().await;
        for label in [
            "local::w-a",
            "control-terminal-ds-c",
            "lib-k::w-1",
            "lib-h::w-1",
            "lib-d::w-1",
            "lib-t::w-1",
            "lib-t::w-2",
        ] {
            desk.window(label);
        }
        for (devserver, library) in [
            ("ds-k", "lib-k"),
            ("ds-h", "lib-h"),
            ("ds-d", "lib-d"),
            ("ds-t", "lib-t"),
        ] {
            desk.state
                .devserver_feed
                .seed_library_id(devserver.into(), library.into());
        }
        for devserver in ["ds-h", "ds-d", "ds-t"] {
            desk.state.devserver_watcher_views.lock().unwrap().insert(
                devserver.into(),
                Arc::new(crate::window_watcher::WatcherViewState::default()),
            );
        }
        desk.state
            .devserver_active_transfers
            .lock()
            .unwrap()
            .insert("lib-h::w-1".into());
        let tmux_record = |window_id: &str| chan_server::WindowRecord {
            window_id: window_id.into(),
            library_id: "lib-t".into(),
            kind: chan_server::WindowKind::Terminal,
            title: format!("Tmux {window_id}"),
            ordinal: 1,
            label: String::new(),
            workspace_path: None,
            prefix: "/terminal".into(),
            token: "tenant-tok".into(),
            persisted: true,
            connected: true,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: Some(chan_server::TmuxWindowMark {
                connection: "shared".into(),
                control: false,
                user_label: false,
            }),
            hidden: false,
            origin: chan_server::WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        desk.state.devserver_feed.register_windows(
            "ds-t".into(),
            Arc::new(Mutex::new(
                crate::window_watcher_wiring::DevserverWindowSnapshot::from(vec![
                    tmux_record("w-1"),
                    tmux_record("w-2"),
                ]),
            )),
        );

        let handle = desk.app.handle();
        let check = |label: &str, expected_redirect: bool, expected_hide: &str| {
            let decision = prepare_inner(handle, label, "occ".into(), false, None, Some(1))
                .unwrap()
                .expect("decision");
            let wire = serde_json::to_value(&decision).unwrap();
            assert_eq!(
                wire.get("close_redirects_to_host")
                    .and_then(serde_json::Value::as_bool),
                Some(expected_redirect),
                "{label}: close_redirects_to_host in {wire}"
            );
            assert_eq!(
                wire.get("hide_consequence")
                    .and_then(serde_json::Value::as_str),
                Some(expected_hide),
                "{label}: hide_consequence in {wire}"
            );
        };

        check("local::w-a", false, "departing");
        check("control-terminal-ds-c", true, "hidden_live");
        check("lib-k::w-1", false, "kept_open");
        check("lib-h::w-1", false, "hidden_live");
        check("lib-d::w-1", false, "departing");
        check("lib-t::w-1", false, "departing");

        desk.state.bury_window("lib-t::w-2", "Tmux w-2");
        check("lib-t::w-1", false, "detach_tmux");
    }
}

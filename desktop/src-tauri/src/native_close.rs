//! Decisions for one native window, before any session or registry discard.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, WebviewWindow};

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
    registered_document_id: Option<String>,
    conflict_unverified: bool,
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
    doc_identity: Option<(u64, u64)>,
    registered_document_id: Option<String>,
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
        if doc.conflict_unverified {
            return false;
        }
        let doc_matches = self.doc_identity == doc.identity
            && self
                .registered_document_id
                .as_ref()
                .is_none_or(|expected| doc.registered_document_id.as_ref() == Some(expected));
        self.occupancy == occupancy
            && reading == Some(self.reading)
            && self
                .exit
                .as_ref()
                .is_none_or(|expected| exit == Some(expected))
            && self.document_edit_revision == document_edit_revision
            && doc_matches
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Decision {
    pub(crate) id: String,
    pub(crate) last_shown: bool,
    pub(crate) other_sessions: usize,
    terminal_exit: bool,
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
    ) -> Decision {
        let native_window = self.identity(label);
        let decision = Decision {
            id: uuid::Uuid::new_v4().to_string(),
            last_shown: reading.others_shown == 0,
            other_sessions: reading.live.saturating_sub(reading.own),
            terminal_exit: exit.is_some(),
        };
        let pending = Pending {
            decision: decision.clone(),
            native_window,
            occupancy,
            reading,
            exit,
            page,
            document_edit_revision,
            doc_identity: doc.identity,
            registered_document_id: doc.registered_document_id,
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
    let (registered_document_id, conflict_unverified) = match snap.support {
        crate::close_preflight::DocumentSupport::Registered { document_id, .. } => {
            (Some(document_id), false)
        }
        crate::close_preflight::DocumentSupport::ConflictUnverified => (None, true),
        _ => (None, false),
    };
    DocSnapshot {
        identity: Some((snap.native_incarnation, snap.started_gen)),
        registered_document_id,
        conflict_unverified,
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
fn closing_set<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    label: &str,
) -> Vec<String> {
    let mut closing = vec![label.to_string()];
    if let Some(devserver_id) = label.strip_prefix("control-terminal-") {
        let windows: Vec<String> = app.webview_windows().into_keys().collect();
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

fn read_close_with_gate<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    label: &str,
) -> Option<last_window::Reading> {
    // Read native visibility before locking `last_window_gate` so macOS
    // `app_is_hidden` never hops to the main thread while the gate is held.
    let base = last_window::read_close(app, state, label)?;
    let buried = last_window::put_away(state);
    let shown = last_window::shown_windows(app, state);
    let closing = closing_set(app, state, label);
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
fn reserve_close_if_current<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    label: &str,
    pending: &Pending,
    occupancy: &str,
    close: bool,
    document_edit_revision: Option<u64>,
) -> Option<Option<last_window::CloseSetReservation>> {
    let base = last_window::read_close(app, state, label);
    let current_exit = pending_exit(state, label);
    let current_doc = doc_snapshot(state, label);
    let closing = closing_set(app, state, label);

    let mut gate = state
        .last_window_gate
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let buried = last_window::put_away(state);
    let shown = last_window::shown_windows(app, state);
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

pub(crate) fn prepare(
    app: &AppHandle,
    label: &str,
    occupancy: String,
    terminal_exit: bool,
) -> Result<Option<Decision>, String> {
    prepare_with_revision(app, label, occupancy, terminal_exit, None)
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
    // The separate terminal application keeps its process-owned lifecycle.
    if !crate::serve::is_workspace_webview_label(label) && !label.starts_with("control-terminal-") {
        return Ok(None);
    }
    let state = app.state::<Arc<AppState>>();
    if state.close_preflight.is_draining_or_exiting() || state.is_shutdown_admission_sealed() {
        return Ok(None);
    }
    verify_close_claim_available(&state, label)?;
    let doc = doc_snapshot(&state, label);
    if doc.conflict_unverified {
        return Err("window close-preflight state is conflicted".to_string());
    }
    let reading = read_close_with_gate(app, &state, label)
        .ok_or_else(|| "the native window is no longer shown".to_string())?;
    let exit = if terminal_exit {
        let Some(exit) = pending_exit(&state, label) else {
            return Ok(None);
        };
        Some(exit)
    } else {
        None
    };
    Ok(Some(state.native_closes.prepare(
        label,
        occupancy,
        reading,
        exit,
        page,
        document_edit_revision,
        doc,
    )))
}

pub(crate) async fn answer<R: NativeCloseRuntime>(
    app: AppHandle<R>,
    window: WebviewWindow<R>,
    id: &str,
    occupancy: &str,
    close: bool,
    moved: Option<MovedTerminal>,
) -> Result<Answer, String> {
    answer_with_revision(app, window, id, occupancy, close, moved, None).await
}

pub(crate) async fn answer_with_revision<R: NativeCloseRuntime>(
    app: AppHandle<R>,
    window: WebviewWindow<R>,
    id: &str,
    occupancy: &str,
    close: bool,
    moved: Option<MovedTerminal>,
    document_edit_revision: Option<u64>,
) -> Result<Answer, String> {
    let state = Arc::clone(app.state::<Arc<AppState>>().inner());
    let label = window.label().to_owned();
    let Some(pending) = state.native_closes.take(&label, id) else {
        return Ok(Answer::Stale);
    };

    // Share exclusive `WindowClaim` with Quit, Disconnect, and bridge window
    // ops when committing a close so two paths cannot race on one surface.
    let mut window_claim = if close {
        let Ok(claim) = try_claim_single_close(&state, &label) else {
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
    let reservation_opt = {
        let app_for_main = app.clone();
        let state_for_main = Arc::clone(&state);
        let label_for_main = label.clone();
        let pending_for_main = pending.clone();
        let occupancy_for_main = occupancy.to_owned();
        crate::window_ops::on_main(&app, move || {
            let reserved = reserve_close_if_current(
                &app_for_main,
                &state_for_main,
                &label_for_main,
                &pending_for_main,
                &occupancy_for_main,
                close,
                document_edit_revision,
            )?;
            // Bound in the turn that verified the window's identity, so the
            // teardown reaps the run that window belongs to.
            let control_guard = label_for_main
                .strip_prefix("control-terminal-")
                .map(|id| crate::native_control_reap_guard(&state_for_main, id, &label_for_main));
            Some((reserved, control_guard))
        })
        .await?
    };
    let Some((mut reservation, control_guard)) = reservation_opt else {
        return Ok(Answer::Stale);
    };

    // An owner can destroy the surface while its asynchronous teardown is
    // still running. Hold Tauri's implicit exit until cleanup finishes; an
    // explicit app quit still follows its existing confirmed shutdown path.
    let mut closing =
        (close && pending.decision.last_shown).then(|| state.native_closes.hold_exit());
    if let Some(exit) = pending.exit {
        let applied = if let Some(window_id) = label.strip_prefix("local::") {
            state
                .embedded()
                .ok_or("local library unavailable")?
                .answer_native_terminal_exit(window_id, &exit, !close)?
        } else {
            let (devserver_id, record) = state
                .devserver_feed
                .record_for_native_label(&label)
                .ok_or("window owner changed")?;
            let snapshot = state.devserver_feed.native_terminal_snapshot(&record)?;
            if close {
                close_remote_window(&state, &devserver_id, &record, Some(&exit)).await?
            } else {
                let conn = state
                    .devservers
                    .get(&devserver_id)
                    .ok_or("window owner disconnected")?;
                let applied =
                    crate::devserver::answer_native_terminal_exit(&conn, &record, &exit, true)
                        .await?;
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
            }
        };
        if !applied {
            return Ok(Answer::Stale);
        }
        if close {
            // The owner already removed the exact row. Its feed also closes
            // this surface; destroy directly so a missed frame cannot delay it.
            window.destroy().map_err(|error| error.to_string())?;
            if let Some(res) = reservation.as_mut() {
                res.commit_awaiting_destroy();
            }
            drop(window_claim.take());
            if pending.decision.last_shown {
                if let Some(hold) = closing.take() {
                    hold.release_for_quit();
                }
                R::quit_after_close(&app);
            }
            return Ok(Answer::Closed);
        }
        return Ok(Answer::Kept);
    }
    if !close {
        return Ok(Answer::Kept);
    }
    if let Some(moved) = moved {
        if let Some(window_id) = label.strip_prefix("local::") {
            state
                .embedded()
                .ok_or("local library unavailable")?
                .prepare_window_move_close(window_id, moved.session.as_deref())?;
        } else if let Some((devserver_id, record)) =
            state.devserver_feed.record_for_native_label(&label)
        {
            let conn = state
                .devservers
                .get(&devserver_id)
                .ok_or("window owner disconnected")?;
            crate::devserver::prepare_window_move_close(&conn, &record, moved.session.as_deref())
                .await?;
        }
    }
    // The final shown remote surface cannot rely on a process-local retry
    // surviving quit. Complete its owning DELETE before normal shutdown.
    let page = pending.page.unwrap_or(crate::serve::PageReading::Other);
    if pending.decision.last_shown
        && label.starts_with("lib-")
        && page == crate::serve::PageReading::Other
    {
        let (devserver_id, record) = state
            .devserver_feed
            .record_for_native_label(&label)
            .ok_or("window owner changed")?;
        close_remote_window(&state, &devserver_id, &record, None).await?;
        window.destroy().map_err(|error| error.to_string())?;
        if let Some(res) = reservation.as_mut() {
            res.commit_awaiting_destroy();
        }
        drop(window_claim.take());
        if let Some(hold) = closing.take() {
            hold.release_for_quit();
        }
        R::quit_after_close(&app);
        return Ok(Answer::Closed);
    }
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
        let desktop = R::desktop(&app).ok_or("this runtime tears down no devserver")?;
        crate::close_control_window_natively(
            &desktop,
            &state,
            devserver_id.to_string(),
            reservation,
            guard,
        )
        .await?;
    } else {
        // Admission is complete. Registry/blob cleanup remains with its existing
        // local owner or the remote pending-delete path.
        crate::close_window_with_page(app.clone(), window, Some(page)).await?;
        if let Some(res) = reservation.as_mut() {
            res.commit_awaiting_destroy();
        }
    }
    drop(window_claim.take());
    if pending.decision.last_shown {
        R::quit_after_close(&app);
    }
    Ok(Answer::Closed)
}

pub(super) async fn close_remote_window(
    state: &AppState,
    devserver_id: &str,
    record: &chan_server::WindowRecord,
    exit: Option<&chan_server::NativeTerminalClaim>,
) -> Result<bool, String> {
    let conn = state
        .devservers
        .get(devserver_id)
        .ok_or("window owner disconnected")?;
    if let Some(exit) = exit {
        if !crate::devserver::answer_native_terminal_exit(&conn, record, exit, false).await? {
            return Ok(false);
        }
    } else {
        crate::devserver::discard_library_window(&conn, &record.window_id).await?;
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
    Ok(true)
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
            if let Err(error) = answer(
                app_answer.clone(),
                window,
                &decision.id,
                &occupancy,
                close,
                None,
            )
            .await
            {
                tracing::warn!(%error, "native close answer failed");
                R::show_close_error(&app_answer, &error);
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
    type Desktop: crate::preflight_driver::DesktopActionHost;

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
            );
            let pending = closes.take("lib-owner::w", &decision.id).unwrap();
            assert_eq!(pending.page, Some(crate::serve::PageReading::Connecting));
        }
        let source = include_str!("native_close.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert!(source.contains(
            "match prepare_with_page(app, label, occupancy.clone(), false, Some(effective_page))"
        ));
        assert!(source.contains("request_without_page_preserving(app, label, page, page);"));
        assert!(source.contains("crate::close_window_with_page(app.clone(), window, Some(page))"));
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
        );
        let second = closes.prepare(
            "local::w",
            "pane-b".into(),
            reading(0, 0, 0),
            None,
            None,
            None,
            DocSnapshot::default(),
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
            registered_document_id: Some("doc-1".into()),
            conflict_unverified: false,
        };
        let decision = closes.prepare(
            "local::w",
            "pane".into(),
            reading(0, 3, 0),
            Some(claim.clone()),
            None,
            Some(7),
            doc.clone(),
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
        // change, or conflicted bridge support all mark the decision stale.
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
                registered_document_id: Some("doc-2".into()),
                ..doc.clone()
            }
        ));
        assert!(!pending.current(
            "pane",
            Some(reading(0, 3, 0)),
            Some(&claim),
            Some(7),
            &DocSnapshot {
                conflict_unverified: true,
                ..doc.clone()
            }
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
}

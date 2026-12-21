//! Host driver traits decoupling desktop close-preflight and teardown
//! orchestration from concrete Tauri webview and dialog calls.
//!
//! Production callers pass `&tauri::AppHandle` (or `TauriReloadHost<R>` for
//! runtime-generic Tauri commands) directly into the orchestration functions;
//! unit tests drive the exact same functions through `ScriptedDesktopDriver`
//! over a real `Arc<AppState>`.

use std::future::Future;
use std::sync::{Arc, Mutex};

use tauri::Manager;

use crate::close_preflight::{
    self, ActiveTransferKind, ClosePreflightEventDetail, ClosePreflightFinalizeDetail,
    MultiWindowPromptSummary, ShutdownTargetAction,
};
use crate::gateway;
use crate::last_window;
use crate::native_dialog::UnconfirmedCloseChoice;
use crate::serve;
use crate::{AppState, ShutdownAction};

/// Point-in-time probe of a live native window taken on the UI thread.
#[derive(Debug, Clone)]
pub(crate) struct WindowProbe {
    #[allow(dead_code)]
    pub label: String,
    pub page: serve::PageReading,
    pub title: String,
    pub visible: bool,
    pub focused: bool,
    pub minimized: bool,
}

/// Exact owner binding captured before prompting or claiming a remote window
/// close so the authoritative DELETE cannot land on a different devserver,
/// feed snapshot, or reconnected generation.
#[derive(Clone)]
pub(crate) struct RemoteCloseTarget {
    pub library_id: String,
    pub devserver_id: String,
    pub bare_id: String,
    pub conn_gen: u64,
    pub snapshot: Arc<Mutex<crate::window_watcher_wiring::DevserverWindowSnapshot>>,
}

/// Structured host notice routed through [`DesktopActionHost::notify_host_event`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostNotice {
    #[cfg_attr(not(windows), allow(dead_code))]
    System {
        level: String,
        message: String,
    },
    UpdateReady {
        version: String,
        installed: bool,
    },
    Gateway {
        level: String,
        scope: String,
        source_id: String,
        source_label: String,
        title: String,
        body: String,
    },
}

/// Minimal page-preflight host interface needed by single-window, multi-window,
/// reload, and destroy-barrier orchestration.
pub(crate) trait PreflightPageHost: Send + Sync + Clone + 'static {
    fn on_main<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> impl Future<Output = Result<T, String>> + Send + 'static;

    /// Best-effort synchronous main-thread scheduling used by RAII drop paths
    /// that cannot await a round-trip.
    fn schedule_on_main(&self, f: impl FnOnce() + Send + 'static);

    /// Report whether a native window with `label` currently exists in the
    /// window manager. Safe to call from any thread without crossing the
    /// platform event loop.
    fn window_exists(&self, label: &str) -> bool;

    /// Read the current page, title, and visibility flags of `label`.
    ///
    /// Main-thread-only contract: callers must invoke `probe_window` strictly
    /// on the main UI thread (for example inside [`Self::on_main`],
    /// [`Self::schedule_on_main`], or a Tauri main-thread window callback).
    /// Calling `probe_window` off the main thread posts `window.url()` onto
    /// wry's event loop, where a nil `WKWebView.URL` can panic on macOS outside
    /// `catch_unwind` and stalls async workers. Use [`Self::window_exists`] for
    /// pure existence checks.
    fn probe_window(&self, label: &str) -> Option<WindowProbe>;

    fn list_window_labels(&self) -> Vec<String>;

    fn dispatch_preflight_event(
        &self,
        label: &str,
        detail: &ClosePreflightEventDetail,
    ) -> Result<(), String>;

    fn dispatch_finalize_event(
        &self,
        label: &str,
        detail: &ClosePreflightFinalizeDetail,
    ) -> Result<(), String>;

    fn hide_launcher_and_focus(&self, label: &str);

    fn prompt_single_window_unverified(
        &self,
        parent_label: Option<&str>,
        title: &str,
        window_title: &str,
        reason: &str,
        active_transfer: ActiveTransferKind,
        confirm_label: &str,
    ) -> impl Future<Output = UnconfirmedCloseChoice> + Send + 'static;

    fn prompt_multi_window_unconfirmed(
        &self,
        parent_label: Option<&str>,
        title: &str,
        summary: &MultiWindowPromptSummary,
        confirm_label: &str,
    ) -> impl Future<Output = UnconfirmedCloseChoice> + Send + 'static;

    fn close_window_graceful(&self, label: &str) -> Result<(), String>;

    fn destroy_window(&self, label: &str) -> Result<(), String>;

    fn reload_in_page(&self, label: &str) -> Result<(), String>;
}

/// Extended desktop action interface for hide, close, connection teardown,
/// tmux detach, and whole-app shutdown orchestration.
pub(crate) trait DesktopActionHost: PreflightPageHost {
    fn resolve_window_label(&self, id: &str) -> String;

    /// Main-thread-only contract: last-window checks read native window
    /// visibility and macOS app-hidden state, which must execute on the UI
    /// thread (`on_main`) rather than blocking an async worker.
    fn last_window_check(
        &self,
        state: &AppState,
        label: &str,
        gesture: last_window::Gesture,
    ) -> Result<(), String>;

    /// Main-thread-only contract: see [`Self::last_window_check`].
    fn last_window_reserve(
        &self,
        state: &AppState,
        label: &str,
        gesture: last_window::Gesture,
    ) -> Result<(Option<last_window::Reading>, last_window::CloseReservation), String>;

    /// Main-thread-only contract: see [`Self::last_window_check`].
    fn last_window_check_set(
        &self,
        state: &AppState,
        labels: &[String],
        gesture: last_window::Gesture,
    ) -> Result<(), String>;

    /// Main-thread-only contract: see [`Self::last_window_check`].
    fn last_window_reserve_set(
        &self,
        state: &AppState,
        labels: &[String],
        gesture: last_window::Gesture,
    ) -> Result<
        (
            Option<last_window::Reading>,
            last_window::CloseSetReservation,
        ),
        String,
    >;

    /// Main-thread-only contract: reads live visibility across sibling tmux
    /// windows via [`PreflightPageHost::probe_window`].
    fn last_shown_tmux_connection(&self, state: &AppState, label: &str)
        -> Option<(String, String)>;

    fn bury_window_now(&self, state: &Arc<AppState>, label: &str);

    fn hide_window_in_place(&self, state: &AppState, label: &str);

    fn hide_control_terminal_in_place(&self, state: &AppState, label: &str) -> Result<(), String>;

    fn prompt_confirm(
        &self,
        title: &str,
        message: &str,
        default_label: &str,
        secondary_label: &str,
    ) -> impl Future<Output = bool> + Send;

    fn show_warning(&self, title: &str, message: &str) -> impl Future<Output = ()> + Send;

    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    fn restore_update_ready_ui(
        &self,
        state: &Arc<AppState>,
        version: &str,
    ) -> impl Future<Output = ()> + Send;

    /// Show the launcher where the user is looking for a latched update
    /// notice and report what the show established. The presentation hands
    /// the notice over itself, on the main thread, to a launcher it finds
    /// settled there; only then does it report a listening launcher.
    fn present_launcher_for_attention(
        &self,
    ) -> impl Future<Output = crate::LauncherPresentation> + Send;

    fn notify_host_event(&self, state: &AppState, event: HostNotice);

    fn discard_remote_window(
        &self,
        state: &AppState,
        target: &RemoteCloseTarget,
        policy: chan_server::CloseOpPolicy,
    ) -> impl Future<Output = Result<chan_server::CloseOutcome, String>> + Send;

    fn tmux_request_rpc(
        &self,
        state: &AppState,
        library_id: &str,
        connection: &str,
        request: chan_server::TmuxRequest,
        expected_devserver: Option<(&str, u64)>,
    ) -> impl Future<Output = Result<(), String>> + Send;

    fn reap_control_terminal_ui(
        &self,
        state: &AppState,
        id: &str,
    ) -> impl Future<Output = ()> + Send;

    fn cascade_gateway_disconnect(
        &self,
        state: &Arc<AppState>,
        id: &str,
        reason: gateway::CascadeReason,
    ) -> impl Future<Output = ()> + Send;

    fn refresh_launcher(&self, state: &AppState);

    fn close_all_launchers_on_main(&self);

    fn register_webview2_windows_on_main(&self, state: &AppState);

    fn retire_webview2_tokens_on_main(&self, state: &AppState, retain_running: bool);

    fn stop_all_embedded(&self, state: &AppState) -> impl Future<Output = ()> + Send;

    fn run_terminal_shutdown_action(
        &self,
        state: &Arc<AppState>,
        action: ShutdownTargetAction,
        explicit: Option<ShutdownAction>,
    );
}

impl PreflightPageHost for tauri::AppHandle {
    fn on_main<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> impl Future<Output = Result<T, String>> + Send + 'static {
        let app = self.clone();
        async move { crate::window_ops::on_main(&app, f).await }
    }

    fn schedule_on_main(&self, f: impl FnOnce() + Send + 'static) {
        let _ = self.run_on_main_thread(f);
    }

    fn window_exists(&self, label: &str) -> bool {
        self.get_webview_window(label).is_some()
    }

    fn probe_window(&self, label: &str) -> Option<WindowProbe> {
        let window = self.get_webview_window(label)?;
        let page = serve::read_page(self, label);
        let title = window.title().unwrap_or_else(|_| label.to_string());
        let visible = window.is_visible().unwrap_or(false);
        let focused = window.is_focused().unwrap_or(false);
        let minimized = window.is_minimized().unwrap_or(false);
        Some(WindowProbe {
            label: label.to_string(),
            page,
            title,
            visible,
            focused,
            minimized,
        })
    }

    fn list_window_labels(&self) -> Vec<String> {
        self.webview_windows().into_keys().collect()
    }

    fn dispatch_preflight_event(
        &self,
        label: &str,
        detail: &ClosePreflightEventDetail,
    ) -> Result<(), String> {
        let Some(window) = self.get_webview_window(label) else {
            return Err(format!("window {label} is not open"));
        };
        close_preflight::dispatch_preflight_event(&window, detail)
    }

    fn dispatch_finalize_event(
        &self,
        label: &str,
        detail: &ClosePreflightFinalizeDetail,
    ) -> Result<(), String> {
        let Some(window) = self.get_webview_window(label) else {
            return Err(format!("window {label} is not open"));
        };
        close_preflight::dispatch_finalize_event(&window, detail)
    }

    fn hide_launcher_and_focus(&self, label: &str) {
        if label == crate::terminal_mode::WINDOW_LABEL {
            crate::terminal_mode::raise_terminal_exec(self);
            return;
        }
        let app_ui = self.clone();
        let lbl_ui = label.to_string();
        let _ = self.run_on_main_thread(move || {
            crate::launcher_panel::hide_for_host(&app_ui, &lbl_ui);
            crate::focus_preflight_window(&app_ui, &lbl_ui);
        });
    }

    fn prompt_single_window_unverified(
        &self,
        parent_label: Option<&str>,
        title: &str,
        window_title: &str,
        reason: &str,
        active_transfer: ActiveTransferKind,
        confirm_label: &str,
    ) -> impl Future<Output = UnconfirmedCloseChoice> + Send + 'static {
        let app = self.clone();
        let parent_label = parent_label.map(str::to_string);
        let title = title.to_string();
        let window_title = window_title.to_string();
        let reason = reason.to_string();
        let confirm_label = confirm_label.to_string();
        async move {
            let parent_win = parent_label.and_then(|lbl| app.get_webview_window(&lbl));
            tokio::task::spawn_blocking(move || {
                close_preflight::prompt_single_window_unverified(
                    parent_win.as_ref(),
                    &title,
                    &window_title,
                    &reason,
                    active_transfer,
                    &confirm_label,
                )
            })
            .await
            .unwrap_or(UnconfirmedCloseChoice::KeepEditing)
        }
    }

    fn prompt_multi_window_unconfirmed(
        &self,
        parent_label: Option<&str>,
        title: &str,
        summary: &MultiWindowPromptSummary,
        confirm_label: &str,
    ) -> impl Future<Output = UnconfirmedCloseChoice> + Send + 'static {
        let app = self.clone();
        let parent_label = parent_label.map(str::to_string);
        let title = title.to_string();
        let summary = summary.clone();
        let confirm_label = confirm_label.to_string();
        async move {
            let parent_win = parent_label.and_then(|lbl| app.get_webview_window(&lbl));
            tokio::task::spawn_blocking(move || {
                close_preflight::prompt_multi_window_unconfirmed(
                    parent_win.as_ref(),
                    &title,
                    &summary,
                    &confirm_label,
                )
            })
            .await
            .unwrap_or(UnconfirmedCloseChoice::KeepEditing)
        }
    }

    fn close_window_graceful(&self, label: &str) -> Result<(), String> {
        let Some(window) = self.get_webview_window(label) else {
            return Err(format!("window {label} is not open"));
        };
        window
            .close()
            .map_err(|err| format!("closing {label}: {err}"))
    }

    fn destroy_window(&self, label: &str) -> Result<(), String> {
        let Some(window) = self.get_webview_window(label) else {
            return Err(format!("window {label} is not open"));
        };
        window
            .destroy()
            .map_err(|err| format!("destroying {label}: {err}"))
    }

    fn reload_in_page(&self, label: &str) -> Result<(), String> {
        let Some(window) = self.get_webview_window(label) else {
            return Err(format!("window {label} is not open"));
        };
        crate::reload_in_page(&window)
    }
}

impl DesktopActionHost for tauri::AppHandle {
    fn resolve_window_label(&self, id: &str) -> String {
        serve::resolve_window_label(self, id)
    }

    fn last_window_check(
        &self,
        state: &AppState,
        label: &str,
        gesture: last_window::Gesture,
    ) -> Result<(), String> {
        last_window::check(self, state, label, gesture)
    }

    fn last_window_reserve(
        &self,
        state: &AppState,
        label: &str,
        gesture: last_window::Gesture,
    ) -> Result<(Option<last_window::Reading>, last_window::CloseReservation), String> {
        last_window::reserve_window(self, state, &state.last_window_gate, label, gesture)
    }

    fn last_window_check_set(
        &self,
        state: &AppState,
        labels: &[String],
        gesture: last_window::Gesture,
    ) -> Result<(), String> {
        last_window::check_set(self, state, labels, gesture)
    }

    fn last_window_reserve_set(
        &self,
        state: &AppState,
        labels: &[String],
        gesture: last_window::Gesture,
    ) -> Result<
        (
            Option<last_window::Reading>,
            last_window::CloseSetReservation,
        ),
        String,
    > {
        last_window::reserve_window_set(self, state, &state.last_window_gate, labels, gesture)
    }

    fn last_shown_tmux_connection(
        &self,
        state: &AppState,
        label: &str,
    ) -> Option<(String, String)> {
        crate::last_shown_tmux_connection_for_window(self, state, label)
    }

    fn bury_window_now(&self, state: &Arc<AppState>, label: &str) {
        serve::bury_window_now(self, state, label);
    }

    fn hide_window_in_place(&self, state: &AppState, label: &str) {
        if let Some(w) = self.get_webview_window(label) {
            let current_title = w.title().unwrap_or_else(|_| label.to_string());
            crate::launcher_panel::close_for_host(self, label);
            let _ = w.hide();
            state.bury_window(label, &current_title);
            crate::rebuild_window_menu(self);
        }
    }

    fn hide_control_terminal_in_place(&self, state: &AppState, label: &str) -> Result<(), String> {
        let Some(w) = self.get_webview_window(label) else {
            return Ok(());
        };
        last_window::check(self, state, label, last_window::Gesture::Hide)?;
        state.mark_silent_hide(label);
        w.close().map_err(|err| {
            state.take_silent_hide(label);
            format!("hiding {label}: {err}")
        })
    }

    fn prompt_confirm(
        &self,
        title: &str,
        message: &str,
        default_label: &str,
        secondary_label: &str,
    ) -> impl Future<Output = bool> + Send {
        let app = self.clone();
        let title = title.to_string();
        let message = message.to_string();
        let default_label = default_label.to_string();
        let secondary_label = secondary_label.to_string();
        async move {
            let (tx, rx) = tokio::sync::oneshot::channel();
            crate::native_dialog::confirm(
                &app,
                &title,
                &message,
                &default_label,
                &secondary_label,
                move |answer| {
                    let _ = tx.send(answer);
                },
            );
            rx.await.unwrap_or(false)
        }
    }

    fn show_warning(&self, title: &str, message: &str) -> impl Future<Output = ()> + Send {
        let title = title.to_string();
        let message = message.to_string();
        async move {
            let _ = tauri::async_runtime::spawn_blocking(move || {
                crate::native_dialog::show_warning_blocking(&title, &message);
            })
            .await;
        }
    }

    fn restore_update_ready_ui(
        &self,
        state: &Arc<AppState>,
        version: &str,
    ) -> impl Future<Output = ()> + Send {
        let app = self.clone();
        let state = Arc::clone(state);
        let version = version.to_string();
        async move {
            #[cfg(any(windows, test))]
            crate::restore_update_ready_ui_with(&app, &state, &version).await;
            #[cfg(not(any(windows, test)))]
            let _ = (&app, &state, &version);
        }
    }

    fn present_launcher_for_attention(
        &self,
    ) -> impl Future<Output = crate::LauncherPresentation> + Send {
        let app = self.clone();
        async move {
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            {
                crate::launcher_panel::show_for_attention(&app).await
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
            {
                let _ = app;
                crate::LauncherPresentation::NoHost
            }
        }
    }

    fn notify_host_event(&self, _state: &AppState, event: HostNotice) {
        match event {
            HostNotice::System { level, message } => {
                crate::emit_system_notice(self, &level, message);
            }
            HostNotice::UpdateReady { version, installed } => {
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                crate::notify_desktop_update_ready(self, &version, installed);
                #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
                let _ = (version, installed);
            }
            HostNotice::Gateway {
                level,
                scope,
                source_id,
                source_label,
                title,
                body,
            } => {
                gateway::emit_notice(
                    self,
                    &level,
                    &scope,
                    &source_id,
                    &source_label,
                    &title,
                    &body,
                );
            }
        }
    }

    fn discard_remote_window(
        &self,
        state: &AppState,
        target: &RemoteCloseTarget,
        policy: chan_server::CloseOpPolicy,
    ) -> impl Future<Output = Result<chan_server::CloseOutcome, String>> + Send {
        crate::discard_devserver_window_exact(state, target, policy)
    }

    fn tmux_request_rpc(
        &self,
        state: &AppState,
        library_id: &str,
        connection: &str,
        request: chan_server::TmuxRequest,
        expected_devserver: Option<(&str, u64)>,
    ) -> impl Future<Output = Result<(), String>> + Send {
        crate::execute_tmux_request_rpc(state, library_id, connection, request, expected_devserver)
    }

    fn reap_control_terminal_ui(
        &self,
        state: &AppState,
        id: &str,
    ) -> impl Future<Output = ()> + Send {
        crate::reap_devserver_control_terminal(self, state, id)
    }

    fn cascade_gateway_disconnect(
        &self,
        state: &Arc<AppState>,
        id: &str,
        reason: gateway::CascadeReason,
    ) -> impl Future<Output = ()> + Send {
        gateway::cascade_disconnect(self, state, id, reason)
    }

    fn refresh_launcher(&self, state: &AppState) {
        crate::refresh_launcher(self, state);
    }

    fn close_all_launchers_on_main(&self) {
        crate::launcher_panel::close_all_on_main(self);
    }

    fn register_webview2_windows_on_main(&self, state: &AppState) {
        #[cfg(windows)]
        for win in self.webview_windows().values() {
            close_preflight::webview2_windows::register_tauri_window(
                &state.close_preflight.webview2,
                win,
            );
        }
        #[cfg(not(windows))]
        let _ = state;
    }

    fn retire_webview2_tokens_on_main(&self, state: &AppState, retain_running: bool) {
        #[cfg(windows)]
        if retain_running {
            close_preflight::webview2_windows::retire_settled_tokens_on_main(
                &state.close_preflight.webview2,
            );
        } else {
            close_preflight::webview2_windows::retire_all_tokens_on_main();
        }
        #[cfg(not(windows))]
        let _ = (state, retain_running);
    }

    fn stop_all_embedded(&self, state: &AppState) -> impl Future<Output = ()> + Send {
        serve::stop_all(state)
    }

    fn run_terminal_shutdown_action(
        &self,
        state: &Arc<AppState>,
        action: ShutdownTargetAction,
        explicit: Option<ShutdownAction>,
    ) {
        crate::execute_terminal_shutdown_action(self.clone(), Arc::clone(state), action, explicit);
    }
}

/// Runtime-generic adapter wrapping `tauri::AppHandle<R>` so commands generic
/// over `R: tauri::Runtime` (such as `reload_window` and `request_tmux_detach`)
/// run the shared preflight orchestration directly under both `Wry` and
/// `tauri::test::MockRuntime`.
pub(crate) struct TauriReloadHost<R: tauri::Runtime> {
    app: tauri::AppHandle<R>,
}

impl<R: tauri::Runtime> Clone for TauriReloadHost<R> {
    fn clone(&self) -> Self {
        Self {
            app: self.app.clone(),
        }
    }
}

impl<R: tauri::Runtime> TauriReloadHost<R> {
    pub(crate) fn new(app: tauri::AppHandle<R>) -> Self {
        Self { app }
    }

    pub(crate) fn app(&self) -> &tauri::AppHandle<R> {
        &self.app
    }
}

impl<R: tauri::Runtime> PreflightPageHost for TauriReloadHost<R> {
    fn on_main<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> impl Future<Output = Result<T, String>> + Send + 'static {
        let app = self.app.clone();
        async move {
            let (tx, rx) = tokio::sync::oneshot::channel();
            app.run_on_main_thread(move || {
                let _ = tx.send(f());
            })
            .map_err(|e| format!("scheduling on main thread: {e}"))?;
            rx.await
                .map_err(|_| "main-thread task dropped before replying".to_string())
        }
    }

    fn schedule_on_main(&self, f: impl FnOnce() + Send + 'static) {
        let _ = self.app.run_on_main_thread(f);
    }

    fn window_exists(&self, label: &str) -> bool {
        self.app.get_webview_window(label).is_some()
    }

    fn probe_window(&self, label: &str) -> Option<WindowProbe> {
        let window = self.app.get_webview_window(label)?;
        let page = serve::read_page(&self.app, label);
        let title = window.title().unwrap_or_else(|_| label.to_string());
        let visible = window.is_visible().unwrap_or(false);
        let focused = window.is_focused().unwrap_or(false);
        let minimized = window.is_minimized().unwrap_or(false);
        Some(WindowProbe {
            label: label.to_string(),
            page,
            title,
            visible,
            focused,
            minimized,
        })
    }

    fn list_window_labels(&self) -> Vec<String> {
        self.app.webview_windows().into_keys().collect()
    }

    fn dispatch_preflight_event(
        &self,
        label: &str,
        detail: &ClosePreflightEventDetail,
    ) -> Result<(), String> {
        let Some(window) = self.app.get_webview_window(label) else {
            return Err(format!("window {label} is not open"));
        };
        close_preflight::dispatch_preflight_event(&window, detail)
    }

    fn dispatch_finalize_event(
        &self,
        label: &str,
        detail: &ClosePreflightFinalizeDetail,
    ) -> Result<(), String> {
        let Some(window) = self.app.get_webview_window(label) else {
            return Err(format!("window {label} is not open"));
        };
        close_preflight::dispatch_finalize_event(&window, detail)
    }

    fn hide_launcher_and_focus(&self, label: &str) {
        let app = self.app.clone();
        let label = label.to_string();
        let _ = self.app.run_on_main_thread(move || {
            if let Some(window) = app.get_webview_window(&label) {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        });
    }

    fn prompt_single_window_unverified(
        &self,
        _parent_label: Option<&str>,
        title: &str,
        window_title: &str,
        reason: &str,
        active_transfer: ActiveTransferKind,
        confirm_label: &str,
    ) -> impl Future<Output = UnconfirmedCloseChoice> + Send + 'static {
        let title = title.to_string();
        let window_title = window_title.to_string();
        let reason = reason.to_string();
        let confirm_label = confirm_label.to_string();
        async move {
            tokio::task::spawn_blocking(move || {
                close_preflight::prompt_single_window_unverified(
                    None,
                    &title,
                    &window_title,
                    &reason,
                    active_transfer,
                    &confirm_label,
                )
            })
            .await
            .unwrap_or(UnconfirmedCloseChoice::KeepEditing)
        }
    }

    fn prompt_multi_window_unconfirmed(
        &self,
        _parent_label: Option<&str>,
        title: &str,
        summary: &MultiWindowPromptSummary,
        confirm_label: &str,
    ) -> impl Future<Output = UnconfirmedCloseChoice> + Send + 'static {
        let title = title.to_string();
        let summary = summary.clone();
        let confirm_label = confirm_label.to_string();
        async move {
            tokio::task::spawn_blocking(move || {
                close_preflight::prompt_multi_window_unconfirmed(
                    None,
                    &title,
                    &summary,
                    &confirm_label,
                )
            })
            .await
            .unwrap_or(UnconfirmedCloseChoice::KeepEditing)
        }
    }

    fn close_window_graceful(&self, label: &str) -> Result<(), String> {
        let Some(window) = self.app.get_webview_window(label) else {
            return Err(format!("window {label} is not open"));
        };
        window
            .close()
            .map_err(|err| format!("closing {label}: {err}"))
    }

    fn destroy_window(&self, label: &str) -> Result<(), String> {
        let Some(window) = self.app.get_webview_window(label) else {
            return Err(format!("window {label} is not open"));
        };
        window
            .destroy()
            .map_err(|err| format!("destroying {label}: {err}"))
    }

    fn reload_in_page(&self, label: &str) -> Result<(), String> {
        let Some(window) = self.app.get_webview_window(label) else {
            return Err(format!("window {label} is not open"));
        };
        crate::reload_in_page(&window)
    }
}

#[cfg(test)]
pub(crate) mod test_driver {
    use std::cell::Cell;
    use std::collections::{HashMap, VecDeque};
    use std::future::Future;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    thread_local! {
        static SCRIPTED_MAIN_THREAD_DEPTH: Cell<usize> = const { Cell::new(0) };
    }

    struct ScriptedMainThreadScope;

    impl Drop for ScriptedMainThreadScope {
        fn drop(&mut self) {
            SCRIPTED_MAIN_THREAD_DEPTH.with(|depth| {
                depth.set(depth.get().saturating_sub(1));
            });
        }
    }

    fn run_on_scripted_main<T>(f: impl FnOnce() -> T) -> T {
        SCRIPTED_MAIN_THREAD_DEPTH.with(|depth| {
            depth.set(depth.get().saturating_add(1));
        });
        let _scope = ScriptedMainThreadScope;
        f()
    }

    fn is_on_scripted_main() -> bool {
        SCRIPTED_MAIN_THREAD_DEPTH.with(|depth| depth.get() > 0)
    }

    use super::{DesktopActionHost, HostNotice, PreflightPageHost, RemoteCloseTarget, WindowProbe};
    use crate::close_preflight::{
        self, ActiveTransferKind, ClosePreflightEventDetail, ClosePreflightFinalizeDetail,
        ClosePreflightFinalized, ClosePreflightReport, FinalizeAction, FinalizeStatus,
        MultiWindowPromptSummary, ShutdownTargetAction, CLOSE_PREFLIGHT_PROTOCOL_VERSION,
    };
    use crate::gateway;
    use crate::last_window;
    use crate::native_dialog::UnconfirmedCloseChoice;
    use crate::serve;
    use crate::{AppState, ShutdownAction};

    /// Simulated native window owned by [`ScriptedDesktopDriver`].
    #[derive(Debug, Clone)]
    pub(crate) struct ScriptedWindow {
        pub label: String,
        pub page: serve::PageReading,
        pub title: String,
        pub visible: bool,
        pub focused: bool,
        pub minimized: bool,
        pub auto_destroy_on_close: bool,
    }

    impl ScriptedWindow {
        pub(crate) fn new(label: impl Into<String>, title: impl Into<String>) -> Self {
            Self {
                label: label.into(),
                page: serve::PageReading::Other,
                title: title.into(),
                visible: true,
                focused: true,
                minimized: false,
                auto_destroy_on_close: true,
            }
        }
    }

    type PreflightHandler = Arc<
        dyn Fn(&ScriptedDesktopDriver, &str, &ClosePreflightEventDetail) -> Result<(), String>
            + Send
            + Sync,
    >;
    type FinalizeHandler = Arc<
        dyn Fn(&ScriptedDesktopDriver, &str, &ClosePreflightFinalizeDetail) -> Result<(), String>
            + Send
            + Sync,
    >;
    type SinglePromptHandler =
        Arc<dyn Fn(&ScriptedDesktopDriver, &str, &str) -> UnconfirmedCloseChoice + Send + Sync>;
    type MultiPromptHandler = Arc<
        dyn Fn(&ScriptedDesktopDriver, &MultiWindowPromptSummary) -> UnconfirmedCloseChoice
            + Send
            + Sync,
    >;
    type ConfirmHandler = Arc<dyn Fn(&ScriptedDesktopDriver, &str, &str) -> bool + Send + Sync>;
    type OnMainHook = Arc<dyn Fn(&ScriptedDesktopDriver, usize) + Send + Sync>;
    type AttentionHandler = Arc<
        dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = crate::LauncherPresentation> + Send>>
            + Send
            + Sync,
    >;
    type UpdateUiEmitHook = Arc<dyn Fn(&ScriptedDesktopDriver) + Send + Sync>;
    type TmuxDetachHook =
        Arc<dyn Fn(&AppState, &str, &str, Option<(&str, u64)>) -> Result<(), String> + Send + Sync>;
    type TmuxRequestHook = Arc<
        dyn Fn(
                &AppState,
                &str,
                &str,
                chan_server::TmuxRequest,
                Option<(&str, u64)>,
            ) -> Result<(), String>
            + Send
            + Sync,
    >;
    type RemoteDiscardHook = Arc<
        dyn Fn(
                &ScriptedDesktopDriver,
                &AppState,
                &RemoteCloseTarget,
                chan_server::CloseOpPolicy,
            ) -> Result<chan_server::CloseOutcome, String>
            + Send
            + Sync,
    >;
    type RemoteCloseHook = Arc<
        dyn Fn(&str, &chan_server::WindowRecord, bool) -> crate::native_close::RemoteClose
            + Send
            + Sync,
    >;
    /// A native close's owning remote close: devserver, window id and whether
    /// it answered a terminal exit.
    pub(crate) type RecordedRemoteClose = (String, String, bool);
    /// What a scripted window's own close answers in place of closing.
    type WindowCloseRefusal = Result<crate::native_close::WindowCloseOutcome, String>;

    /// One event the driver dispatched to a page.
    #[derive(Debug, Clone)]
    pub(crate) enum DispatchedEvent {
        Preflight(ClosePreflightEventDetail),
        Finalize(ClosePreflightFinalizeDetail),
    }

    struct ScriptedDriverInner {
        state: Arc<AppState>,
        windows: Mutex<HashMap<String, ScriptedWindow>>,
        on_preflight: Mutex<Option<PreflightHandler>>,
        on_finalize: Mutex<Option<FinalizeHandler>>,
        single_prompt_choices: Mutex<VecDeque<UnconfirmedCloseChoice>>,
        single_prompt_hook: Mutex<Option<SinglePromptHandler>>,
        single_prompt_bodies: Mutex<Vec<(String, String, String)>>,
        multi_prompt_choices: Mutex<VecDeque<UnconfirmedCloseChoice>>,
        multi_prompt_hook: Mutex<Option<MultiPromptHandler>>,
        multi_prompt_parents: Mutex<Vec<Option<String>>>,
        confirm_choices: Mutex<VecDeque<bool>>,
        confirm_hook: Mutex<Option<ConfirmHandler>>,
        on_main_hook: Mutex<Option<OnMainHook>>,
        on_main_fail_at: Mutex<Option<usize>>,
        reload_in_page_error: Mutex<Option<String>>,
        tmux_detach_hook: Mutex<Option<TmuxDetachHook>>,
        tmux_request_hook: Mutex<Option<TmuxRequestHook>>,
        remote_discard_hook: Mutex<Option<RemoteDiscardHook>>,
        remote_close_hook: Mutex<Option<RemoteCloseHook>>,
        remote_closes: Mutex<Vec<RecordedRemoteClose>>,
        committed_window_closes: Mutex<Vec<(String, serve::PageReading)>>,
        window_close_refusals: Mutex<HashMap<String, WindowCloseRefusal>>,
        destroy_errors: Mutex<HashMap<String, String>>,
        quits_after_close: AtomicUsize,
        page_readings: Mutex<HashMap<String, serve::PageReading>>,
        on_main_calls: AtomicUsize,
        on_main_probe_calls: AtomicUsize,
        off_main_probe_calls: AtomicUsize,
        on_main_visibility_calls: AtomicUsize,
        off_main_visibility_calls: AtomicUsize,
        panic_on_off_main_probe: AtomicBool,
        dispatched_preflight: Mutex<Vec<(String, ClosePreflightEventDetail)>>,
        dispatched_finalize: Mutex<Vec<(String, ClosePreflightFinalizeDetail)>>,
        dispatched_events: Mutex<Vec<(String, DispatchedEvent)>>,
        graceful_closes: Mutex<Vec<String>>,
        destroyed_windows: Mutex<Vec<String>>,
        reloaded_in_page: Mutex<Vec<String>>,
        focused_labels: Mutex<Vec<String>>,
        buried_labels: Mutex<Vec<String>>,
        hidden_in_place: Mutex<Vec<String>>,
        hidden_control_terminals: Mutex<Vec<String>>,
        notices: Mutex<Vec<HostNotice>>,
        warnings: Mutex<Vec<(String, String)>>,
        restored_update_ui: Mutex<Vec<String>>,
        remote_discards: Mutex<Vec<(String, String, u64, chan_server::CloseOpPolicy)>>,
        tmux_detaches: Mutex<Vec<RecordedTmuxDetach>>,
        tmux_requests: Mutex<Vec<RecordedTmuxRequest>>,
        reaped_control_terminals: Mutex<Vec<String>>,
        cascaded_gateways: Mutex<Vec<(String, gateway::CascadeReason)>>,
        launcher_refreshes: AtomicUsize,
        launchers_closed: AtomicUsize,
        presentations: Mutex<VecDeque<ScriptedPresentation>>,
        presentation_calls: AtomicUsize,
        attention: Mutex<Option<AttentionHandler>>,
        update_ui_emit_hook: Mutex<Option<UpdateUiEmitHook>>,
        webview2_subscriptions: Mutex<HashMap<(close_preflight::WebView2Udf, u64), u32>>,
        embedded_stopped: AtomicUsize,
        terminal_shutdown_actions: Mutex<Vec<ShutdownTargetAction>>,
    }

    pub(crate) type RecordedTmuxDetach = (String, String, Option<(String, u64)>);
    pub(crate) type RecordedTmuxRequest = (
        String,
        String,
        chan_server::TmuxRequest,
        Option<(String, u64)>,
    );

    /// The outcome a scripted launcher presentation reports. One that ends
    /// listening stands for a launcher its hand-over found settled, so the
    /// driver hands the latched notice over in a main-thread turn first.
    pub(crate) enum ScriptedPresentation {
        /// Reported at once.
        Now(crate::LauncherPresentation),
        /// Reported when the test sends it, as a show still running.
        Held(tokio::sync::oneshot::Receiver<crate::LauncherPresentation>),
    }

    /// Test double implementing both [`PreflightPageHost`] and
    /// [`DesktopActionHost`] over a real `Arc<AppState>`.
    ///
    /// Dispatches round-trip through `build_preflight_eval_js` and
    /// `build_finalize_eval_js` so tests verify real JSON CustomEvent payloads
    /// and deliver page replies through `state.close_preflight.registry`.
    #[derive(Clone)]
    pub(crate) struct ScriptedDesktopDriver {
        inner: Arc<ScriptedDriverInner>,
    }

    #[allow(dead_code)]
    impl ScriptedDesktopDriver {
        pub(crate) fn new(state: Arc<AppState>) -> Self {
            Self {
                inner: Arc::new(ScriptedDriverInner {
                    state,
                    windows: Mutex::new(HashMap::new()),
                    on_preflight: Mutex::new(None),
                    on_finalize: Mutex::new(None),
                    single_prompt_choices: Mutex::new(VecDeque::new()),
                    single_prompt_hook: Mutex::new(None),
                    single_prompt_bodies: Mutex::new(Vec::new()),
                    multi_prompt_choices: Mutex::new(VecDeque::new()),
                    multi_prompt_hook: Mutex::new(None),
                    multi_prompt_parents: Mutex::new(Vec::new()),
                    confirm_choices: Mutex::new(VecDeque::new()),
                    confirm_hook: Mutex::new(None),
                    on_main_hook: Mutex::new(None),
                    on_main_fail_at: Mutex::new(None),
                    reload_in_page_error: Mutex::new(None),
                    tmux_detach_hook: Mutex::new(None),
                    tmux_request_hook: Mutex::new(None),
                    remote_discard_hook: Mutex::new(None),
                    remote_close_hook: Mutex::new(None),
                    remote_closes: Mutex::new(Vec::new()),
                    committed_window_closes: Mutex::new(Vec::new()),
                    window_close_refusals: Mutex::new(HashMap::new()),
                    destroy_errors: Mutex::new(HashMap::new()),
                    quits_after_close: AtomicUsize::new(0),
                    page_readings: Mutex::new(HashMap::new()),
                    on_main_calls: AtomicUsize::new(0),
                    on_main_probe_calls: AtomicUsize::new(0),
                    off_main_probe_calls: AtomicUsize::new(0),
                    on_main_visibility_calls: AtomicUsize::new(0),
                    off_main_visibility_calls: AtomicUsize::new(0),
                    panic_on_off_main_probe: AtomicBool::new(true),
                    dispatched_preflight: Mutex::new(Vec::new()),
                    dispatched_finalize: Mutex::new(Vec::new()),
                    dispatched_events: Mutex::new(Vec::new()),
                    graceful_closes: Mutex::new(Vec::new()),
                    destroyed_windows: Mutex::new(Vec::new()),
                    reloaded_in_page: Mutex::new(Vec::new()),
                    focused_labels: Mutex::new(Vec::new()),
                    buried_labels: Mutex::new(Vec::new()),
                    hidden_in_place: Mutex::new(Vec::new()),
                    hidden_control_terminals: Mutex::new(Vec::new()),
                    notices: Mutex::new(Vec::new()),
                    warnings: Mutex::new(Vec::new()),
                    restored_update_ui: Mutex::new(Vec::new()),
                    remote_discards: Mutex::new(Vec::new()),
                    tmux_detaches: Mutex::new(Vec::new()),
                    tmux_requests: Mutex::new(Vec::new()),
                    reaped_control_terminals: Mutex::new(Vec::new()),
                    cascaded_gateways: Mutex::new(Vec::new()),
                    launcher_refreshes: AtomicUsize::new(0),
                    launchers_closed: AtomicUsize::new(0),
                    presentations: Mutex::new(VecDeque::new()),
                    presentation_calls: AtomicUsize::new(0),
                    attention: Mutex::new(None),
                    update_ui_emit_hook: Mutex::new(None),
                    webview2_subscriptions: Mutex::new(HashMap::new()),
                    embedded_stopped: AtomicUsize::new(0),
                    terminal_shutdown_actions: Mutex::new(Vec::new()),
                }),
            }
        }

        pub(crate) fn state(&self) -> &Arc<AppState> {
            &self.inner.state
        }

        /// Open a simulated window and reserve its incarnation in the real
        /// preflight registry.
        pub(crate) fn add_window(&self, window: ScriptedWindow) -> u64 {
            let label = window.label.clone();
            let _ = self.inner.state.native_closes.identity(&label);
            let inc = self
                .inner
                .state
                .close_preflight
                .registry
                .reserve_incarnation(&label);
            self.inner.windows.lock().unwrap().insert(label, window);
            inc
        }

        pub(crate) fn set_page_reading(&self, label: &str, page: Option<serve::PageReading>) {
            let mut readings = self.inner.page_readings.lock().unwrap();
            match page {
                Some(page) => {
                    readings.insert(label.to_string(), page);
                }
                None => {
                    readings.remove(label);
                }
            }
        }

        /// Open a simulated window and register a document id in the real
        /// preflight registry.
        pub(crate) fn add_registered_window(
            &self,
            label: impl Into<String>,
            title: impl Into<String>,
            document_id: impl Into<String>,
        ) -> u64 {
            let label = label.into();
            let inc = self.add_window(ScriptedWindow::new(label.clone(), title));
            self.inner
                .state
                .close_preflight
                .registry
                .register_page(&label, document_id.into(), CLOSE_PREFLIGHT_PROTOCOL_VERSION)
                .expect("register scripted window");
            inc
        }

        pub(crate) fn has_window(&self, label: &str) -> bool {
            self.inner.windows.lock().unwrap().contains_key(label)
        }

        pub(crate) fn set_preflight_handler<F>(&self, handler: F)
        where
            F: Fn(&ScriptedDesktopDriver, &str, &ClosePreflightEventDetail) -> Result<(), String>
                + Send
                + Sync
                + 'static,
        {
            *self.inner.on_preflight.lock().unwrap() = Some(Arc::new(handler));
        }

        pub(crate) fn set_finalize_handler<F>(&self, handler: F)
        where
            F: Fn(
                    &ScriptedDesktopDriver,
                    &str,
                    &ClosePreflightFinalizeDetail,
                ) -> Result<(), String>
                + Send
                + Sync
                + 'static,
        {
            *self.inner.on_finalize.lock().unwrap() = Some(Arc::new(handler));
        }

        /// Install default clean-page preflight and finalize responders that
        /// reply through the real `ClosePreflightRegistry`.
        pub(crate) fn install_clean_page_responders(&self) {
            self.set_preflight_handler(|driver, label, detail| {
                let doc_id = detail
                    .document_id
                    .clone()
                    .unwrap_or_else(|| format!("doc-{label}"));
                let reg = &driver.state().close_preflight.registry;
                reg.handle_ack(label, &detail.request_id, &doc_id)?;
                let decision = (detail.mode == close_preflight::ClosePreflightMode::Interactive)
                    .then(|| "clean".to_string());
                reg.handle_report(
                    label,
                    ClosePreflightReport {
                        request_id: detail.request_id.clone(),
                        document_id: doc_id,
                        phase: "done".to_string(),
                        window_title: label.to_string(),
                        unconfirmed_count: 0,
                        all_copies_stored: true,
                        copy_failure_reasons: Vec::new(),
                        tab_names: Vec::new(),
                        tabs: Vec::new(),
                        document_edit_revision: 1,
                        decision,
                    },
                )
            });
            self.set_finalize_handler(|driver, label, detail| {
                let reg = &driver.state().close_preflight.registry;
                match detail.action {
                    FinalizeAction::FreezeAndVerify => reg.handle_finalized(
                        label,
                        ClosePreflightFinalized {
                            operation_id: detail.operation_id.clone(),
                            request_id: detail.request_id.clone(),
                            document_id: detail.document_id.clone(),
                            status: FinalizeStatus::FrozenOk,
                            short_lease_disarmed: detail.disarm_short_lease.unwrap_or(false),
                            verified_targets: detail.targets.clone().unwrap_or_default(),
                            updated_report: None,
                            reasons: Vec::new(),
                        },
                    ),
                    FinalizeAction::CommitDiscard => reg.handle_finalized(
                        label,
                        ClosePreflightFinalized {
                            operation_id: detail.operation_id.clone(),
                            request_id: detail.request_id.clone(),
                            document_id: detail.document_id.clone(),
                            status: FinalizeStatus::DiscardedOk,
                            short_lease_disarmed: true,
                            verified_targets: detail.targets.clone().unwrap_or_default(),
                            updated_report: None,
                            reasons: Vec::new(),
                        },
                    ),
                    FinalizeAction::RenewLease => reg.handle_finalized(
                        label,
                        ClosePreflightFinalized {
                            operation_id: detail.operation_id.clone(),
                            request_id: detail.request_id.clone(),
                            document_id: detail.document_id.clone(),
                            status: FinalizeStatus::LeaseRenewed,
                            short_lease_disarmed: false,
                            verified_targets: Vec::new(),
                            updated_report: None,
                            reasons: Vec::new(),
                        },
                    ),
                    FinalizeAction::CommitPoint
                    | FinalizeAction::Resume
                    | FinalizeAction::ResumeAndRestore => Ok(()),
                }
            });
        }

        pub(crate) fn push_single_prompt_choice(&self, choice: UnconfirmedCloseChoice) {
            self.inner
                .single_prompt_choices
                .lock()
                .unwrap()
                .push_back(choice);
        }

        pub(crate) fn set_single_prompt_hook<F>(&self, hook: F)
        where
            F: Fn(&ScriptedDesktopDriver, &str, &str) -> UnconfirmedCloseChoice
                + Send
                + Sync
                + 'static,
        {
            *self.inner.single_prompt_hook.lock().unwrap() = Some(Arc::new(hook));
        }

        pub(crate) fn push_multi_prompt_choice(&self, choice: UnconfirmedCloseChoice) {
            self.inner
                .multi_prompt_choices
                .lock()
                .unwrap()
                .push_back(choice);
        }

        pub(crate) fn set_multi_prompt_hook<F>(&self, hook: F)
        where
            F: Fn(&ScriptedDesktopDriver, &MultiWindowPromptSummary) -> UnconfirmedCloseChoice
                + Send
                + Sync
                + 'static,
        {
            *self.inner.multi_prompt_hook.lock().unwrap() = Some(Arc::new(hook));
        }

        pub(crate) fn push_confirm_choice(&self, choice: bool) {
            self.inner.confirm_choices.lock().unwrap().push_back(choice);
        }

        pub(crate) fn set_confirm_hook<F>(&self, hook: F)
        where
            F: Fn(&ScriptedDesktopDriver, &str, &str) -> bool + Send + Sync + 'static,
        {
            *self.inner.confirm_hook.lock().unwrap() = Some(Arc::new(hook));
        }

        pub(crate) fn set_on_main_hook<F>(&self, hook: F)
        where
            F: Fn(&ScriptedDesktopDriver, usize) + Send + Sync + 'static,
        {
            *self.inner.on_main_hook.lock().unwrap() = Some(Arc::new(hook));
        }

        pub(crate) fn fail_on_main_at(&self, turn: usize) {
            *self.inner.on_main_fail_at.lock().unwrap() = Some(turn);
        }

        pub(crate) fn set_reload_in_page_error(&self, error: Option<String>) {
            *self.inner.reload_in_page_error.lock().unwrap() = error;
        }

        /// Script the next launcher presentation's outcome; unscripted
        /// presentations on a visible host find a listening launcher.
        pub(crate) fn push_presentation(&self, presentation: ScriptedPresentation) {
            self.inner
                .presentations
                .lock()
                .unwrap()
                .push_back(presentation);
        }

        pub(crate) fn presentation_calls(&self) -> usize {
            self.inner.presentation_calls.load(Ordering::SeqCst)
        }

        /// Present the launcher on a visible host through `attention`, the
        /// launcher's own presentation over scripted webview steps, in place
        /// of the scripted outcomes.
        pub(crate) fn set_attention<F>(&self, attention: F)
        where
            F: Fn() -> std::pin::Pin<Box<dyn Future<Output = crate::LauncherPresentation> + Send>>
                + Send
                + Sync
                + 'static,
        {
            *self.inner.attention.lock().unwrap() = Some(Arc::new(attention));
        }

        /// Run `hook` each time a latched update notice is handed to the
        /// launchers, after it is recorded.
        pub(crate) fn set_update_ui_emit_hook<F>(&self, hook: F)
        where
            F: Fn(&ScriptedDesktopDriver) + Send + Sync + 'static,
        {
            *self.inner.update_ui_emit_hook.lock().unwrap() = Some(Arc::new(hook));
        }

        /// Record a latched update notice as handed to the launchers: the
        /// update-ready event, then the postponed warning.
        pub(crate) fn emit_update_ui_replay(
            &self,
            state: &AppState,
            replay: crate::PendingUpdateUiReplay,
        ) {
            self.notify_host_event(
                state,
                HostNotice::UpdateReady {
                    version: replay.version,
                    installed: replay.installed,
                },
            );
            self.notify_host_event(
                state,
                HostNotice::Gateway {
                    level: "warning".to_string(),
                    scope: "desktop".to_string(),
                    source_id: "desktop".to_string(),
                    source_label: "chan-desktop".to_string(),
                    title: replay.notice_title,
                    body: replay.notice_body,
                },
            );
            let hook = self.inner.update_ui_emit_hook.lock().unwrap().clone();
            if let Some(hook) = hook {
                hook(self);
            }
        }

        /// The versions of the update notices handed to the launchers, in
        /// order.
        pub(crate) fn emitted_update_versions(&self) -> Vec<String> {
            self.inner
                .notices
                .lock()
                .unwrap()
                .iter()
                .filter_map(|notice| match notice {
                    HostNotice::UpdateReady { version, .. } => Some(version.clone()),
                    _ => None,
                })
                .collect()
        }

        pub(crate) fn subscribe_webview2_process(
            &self,
            udf: close_preflight::WebView2Udf,
            pid: u32,
        ) -> (u64, Arc<close_preflight::WebView2ProcessSignal>) {
            let (generation, signal) = self
                .inner
                .state
                .close_preflight
                .webview2
                .record_process(udf, pid);
            self.inner
                .webview2_subscriptions
                .lock()
                .unwrap()
                .insert((udf, generation), pid);
            (generation, signal)
        }

        /// Simulate a COM `BrowserProcessExited` callback: succeeds ONLY while
        /// `(udf, generation)` still holds an active subscription token.
        pub(crate) fn deliver_webview2_exit(
            &self,
            udf: close_preflight::WebView2Udf,
            generation: u64,
            normal: bool,
        ) -> bool {
            let pid = {
                let map = self.inner.webview2_subscriptions.lock().unwrap();
                map.get(&(udf, generation)).copied()
            };
            let Some(pid) = pid else {
                return false;
            };
            let recorded = self
                .inner
                .state
                .close_preflight
                .webview2
                .record_process_exit(udf, generation, pid, normal);
            if recorded {
                self.inner
                    .webview2_subscriptions
                    .lock()
                    .unwrap()
                    .remove(&(udf, generation));
            }
            recorded
        }

        pub(crate) fn active_webview2_subscriptions(
            &self,
        ) -> Vec<(close_preflight::WebView2Udf, u64)> {
            let mut keys: Vec<_> = self
                .inner
                .webview2_subscriptions
                .lock()
                .unwrap()
                .keys()
                .copied()
                .collect();
            keys.sort();
            keys
        }

        pub(crate) fn set_tmux_detach_hook<F>(&self, hook: F)
        where
            F: Fn(&AppState, &str, &str, Option<(&str, u64)>) -> Result<(), String>
                + Send
                + Sync
                + 'static,
        {
            *self.inner.tmux_detach_hook.lock().unwrap() = Some(Arc::new(hook));
        }

        pub(crate) fn set_tmux_request_hook<F>(&self, hook: F)
        where
            F: Fn(
                    &AppState,
                    &str,
                    &str,
                    chan_server::TmuxRequest,
                    Option<(&str, u64)>,
                ) -> Result<(), String>
                + Send
                + Sync
                + 'static,
        {
            *self.inner.tmux_request_hook.lock().unwrap() = Some(Arc::new(hook));
        }

        pub(crate) fn set_remote_discard_hook<F>(&self, hook: F)
        where
            F: Fn(
                    &ScriptedDesktopDriver,
                    &AppState,
                    &RemoteCloseTarget,
                    chan_server::CloseOpPolicy,
                ) -> Result<chan_server::CloseOutcome, String>
                + Send
                + Sync
                + 'static,
        {
            *self.inner.remote_discard_hook.lock().unwrap() = Some(Arc::new(hook));
        }

        /// Script how a native close's owning remote close ends; unscripted
        /// ones commit.
        pub(crate) fn set_remote_close_hook<F>(&self, hook: F)
        where
            F: Fn(&str, &chan_server::WindowRecord, bool) -> crate::native_close::RemoteClose
                + Send
                + Sync
                + 'static,
        {
            *self.inner.remote_close_hook.lock().unwrap() = Some(Arc::new(hook));
        }

        /// Make `destroy_window(label)` fail with `error`, leaving the window
        /// open, or succeed again with `None`.
        pub(crate) fn set_destroy_error(&self, label: &str, error: Option<String>) {
            let mut errors = self.inner.destroy_errors.lock().unwrap();
            match error {
                Some(error) => errors.insert(label.to_string(), error),
                None => errors.remove(label),
            };
        }

        /// Make `label`'s own close record nothing, leave the window open
        /// and answer `refusal`.
        pub(crate) fn refuse_window_close(
            &self,
            label: &str,
            refusal: Result<crate::native_close::WindowCloseOutcome, String>,
        ) {
            self.inner
                .window_close_refusals
                .lock()
                .unwrap()
                .insert(label.to_string(), refusal);
        }

        pub(crate) fn remote_closes(&self) -> Vec<RecordedRemoteClose> {
            self.inner.remote_closes.lock().unwrap().clone()
        }

        pub(crate) fn committed_window_closes(&self) -> Vec<(String, serve::PageReading)> {
            self.inner.committed_window_closes.lock().unwrap().clone()
        }

        pub(crate) fn quits_after_close(&self) -> usize {
            self.inner.quits_after_close.load(Ordering::SeqCst)
        }

        /// Simulate native window destruction and replacement with a new
        /// incarnation and optional fresh document registration.
        pub(crate) fn replace_window(
            &self,
            label: &str,
            title: impl Into<String>,
            document_id: Option<&str>,
        ) -> u64 {
            self.remove_window_and_notify_destroyed(label);
            let inc = self.add_window(ScriptedWindow::new(label, title));
            if let Some(doc) = document_id {
                self.inner
                    .state
                    .close_preflight
                    .registry
                    .register_page(label, doc.to_string(), CLOSE_PREFLIGHT_PROTOCOL_VERSION)
                    .expect("register replacement window");
            }
            inc
        }

        pub(crate) fn single_prompt_bodies(&self) -> Vec<(String, String, String)> {
            self.inner.single_prompt_bodies.lock().unwrap().clone()
        }

        pub(crate) fn buried_labels(&self) -> Vec<String> {
            self.inner.buried_labels.lock().unwrap().clone()
        }

        pub(crate) fn hidden_in_place(&self) -> Vec<String> {
            self.inner.hidden_in_place.lock().unwrap().clone()
        }

        pub(crate) fn hidden_control_terminals(&self) -> Vec<String> {
            self.inner.hidden_control_terminals.lock().unwrap().clone()
        }

        pub(crate) fn warnings(&self) -> Vec<(String, String)> {
            self.inner.warnings.lock().unwrap().clone()
        }

        pub(crate) fn restored_update_ui(&self) -> Vec<String> {
            self.inner.restored_update_ui.lock().unwrap().clone()
        }

        pub(crate) fn multi_prompt_parents(&self) -> Vec<Option<String>> {
            self.inner.multi_prompt_parents.lock().unwrap().clone()
        }

        pub(crate) fn focused_labels(&self) -> Vec<String> {
            self.inner.focused_labels.lock().unwrap().clone()
        }

        pub(crate) fn reloaded_in_page(&self) -> Vec<String> {
            self.inner.reloaded_in_page.lock().unwrap().clone()
        }

        /// Simulate a native window being destroyed externally without going
        /// through `close_window_graceful` or `destroy_window`.
        pub(crate) fn destroy_window_externally(&self, label: &str) {
            self.remove_window_and_notify_destroyed(label);
        }

        pub(crate) fn is_window_visible(&self, label: &str) -> Option<bool> {
            self.inner
                .windows
                .lock()
                .unwrap()
                .get(label)
                .map(|w| w.visible)
        }

        pub(crate) fn dispatched_preflight(&self) -> Vec<(String, ClosePreflightEventDetail)> {
            self.inner.dispatched_preflight.lock().unwrap().clone()
        }

        pub(crate) fn dispatched_finalize(&self) -> Vec<(String, ClosePreflightFinalizeDetail)> {
            self.inner.dispatched_finalize.lock().unwrap().clone()
        }

        /// Every preflight and finalize event sent to a page, in the order
        /// they were sent.
        pub(crate) fn dispatched_events(&self) -> Vec<(String, DispatchedEvent)> {
            self.inner.dispatched_events.lock().unwrap().clone()
        }

        /// Make `label` stay open when it is asked to close.
        pub(crate) fn ignore_close_requests(&self, label: &str) {
            if let Some(window) = self.inner.windows.lock().unwrap().get_mut(label) {
                window.auto_destroy_on_close = false;
            }
        }

        pub(crate) fn restored_labels(&self) -> Vec<String> {
            self.inner
                .dispatched_finalize
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, d)| d.action == FinalizeAction::ResumeAndRestore)
                .map(|(label, _)| label.clone())
                .collect()
        }

        pub(crate) fn destroyed_windows(&self) -> Vec<String> {
            self.inner.destroyed_windows.lock().unwrap().clone()
        }

        pub(crate) fn graceful_closes(&self) -> Vec<String> {
            self.inner.graceful_closes.lock().unwrap().clone()
        }

        pub(crate) fn notices(&self) -> Vec<HostNotice> {
            self.inner.notices.lock().unwrap().clone()
        }

        pub(crate) fn remote_discards(
            &self,
        ) -> Vec<(String, String, u64, chan_server::CloseOpPolicy)> {
            self.inner.remote_discards.lock().unwrap().clone()
        }

        pub(crate) fn tmux_detaches(&self) -> Vec<RecordedTmuxDetach> {
            self.inner.tmux_detaches.lock().unwrap().clone()
        }

        pub(crate) fn tmux_requests(&self) -> Vec<RecordedTmuxRequest> {
            self.inner.tmux_requests.lock().unwrap().clone()
        }

        pub(crate) fn cascaded_gateways(&self) -> Vec<(String, gateway::CascadeReason)> {
            self.inner.cascaded_gateways.lock().unwrap().clone()
        }

        pub(crate) fn terminal_shutdown_actions(&self) -> Vec<ShutdownTargetAction> {
            self.inner.terminal_shutdown_actions.lock().unwrap().clone()
        }

        pub(crate) fn on_main_probe_calls(&self) -> usize {
            self.inner.on_main_probe_calls.load(Ordering::SeqCst)
        }

        pub(crate) fn off_main_probe_calls(&self) -> usize {
            self.inner.off_main_probe_calls.load(Ordering::SeqCst)
        }

        pub(crate) fn on_main_visibility_calls(&self) -> usize {
            self.inner.on_main_visibility_calls.load(Ordering::SeqCst)
        }

        pub(crate) fn off_main_visibility_calls(&self) -> usize {
            self.inner.off_main_visibility_calls.load(Ordering::SeqCst)
        }

        pub(crate) fn set_panic_on_off_main_probe(&self, should_panic: bool) {
            self.inner
                .panic_on_off_main_probe
                .store(should_panic, Ordering::SeqCst);
        }

        /// Run `f` as a scripted main-thread turn runs it, for a test that
        /// calls a main-thread-only host method directly.
        pub(crate) fn run_as_main<T>(&self, f: impl FnOnce() -> T) -> T {
            run_on_scripted_main(f)
        }

        fn assert_on_main(&self, method: &str) {
            if is_on_scripted_main() {
                self.inner
                    .on_main_visibility_calls
                    .fetch_add(1, Ordering::SeqCst);
            } else {
                self.inner
                    .off_main_visibility_calls
                    .fetch_add(1, Ordering::SeqCst);
                if self.inner.panic_on_off_main_probe.load(Ordering::SeqCst) {
                    panic!("{method} called off the main thread");
                }
            }
        }

        fn remove_window_and_notify_destroyed(&self, label: &str) {
            self.inner.windows.lock().unwrap().remove(label);
            self.inner.state.native_closes.forget(label);
            self.inner
                .state
                .close_preflight
                .registry
                .on_window_destroyed(label, None);
            self.inner
                .state
                .close_preflight
                .claims
                .invalidate_for_destroy(label, None);
            self.inner
                .state
                .close_preflight
                .destroy_barriers
                .mark_destroyed(label);
            self.inner
                .state
                .last_window_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear_label(label);
        }

        fn shown_labels_excluding(&self, gone: &std::collections::HashSet<String>) -> Vec<String> {
            self.inner
                .windows
                .lock()
                .unwrap()
                .values()
                .filter(|w| {
                    last_window::keeps_chan_running(&w.label)
                        && !gone.contains(&w.label)
                        && (w.visible || w.minimized)
                })
                .map(|w| w.label.clone())
                .collect()
        }
    }

    fn round_trip_eval_json<T: serde::de::DeserializeOwned>(js: &str) -> Result<T, String> {
        let start = js
            .find("detail: ")
            .ok_or_else(|| format!("missing detail payload in eval JS: {js}"))?
            + "detail: ".len();
        let end = js
            .rfind(" }));")
            .ok_or_else(|| format!("missing closing detail trailer in eval JS: {js}"))?;
        serde_json::from_str(&js[start..end])
            .map_err(|err| format!("round-tripping eval JSON payload: {err}"))
    }

    impl PreflightPageHost for ScriptedDesktopDriver {
        fn on_main<T: Send + 'static>(
            &self,
            f: impl FnOnce() -> T + Send + 'static,
        ) -> impl Future<Output = Result<T, String>> + Send + 'static {
            let driver = self.clone();
            async move {
                let turn = driver.inner.on_main_calls.fetch_add(1, Ordering::SeqCst) + 1;
                let hook = driver.inner.on_main_hook.lock().unwrap().clone();
                if let Some(hook) = hook {
                    hook(&driver, turn);
                }
                if *driver.inner.on_main_fail_at.lock().unwrap() == Some(turn) {
                    return Err(format!("simulated on_main failure at turn {turn}"));
                }
                tokio::task::yield_now().await;
                Ok(run_on_scripted_main(f))
            }
        }

        fn schedule_on_main(&self, f: impl FnOnce() + Send + 'static) {
            run_on_scripted_main(f);
        }

        fn window_exists(&self, label: &str) -> bool {
            self.has_window(label)
        }

        fn probe_window(&self, label: &str) -> Option<WindowProbe> {
            if is_on_scripted_main() {
                self.inner
                    .on_main_probe_calls
                    .fetch_add(1, Ordering::SeqCst);
            } else {
                self.inner
                    .off_main_probe_calls
                    .fetch_add(1, Ordering::SeqCst);
                if self.inner.panic_on_off_main_probe.load(Ordering::SeqCst) {
                    panic!("PreflightPageHost::probe_window({label:?}) called off the main thread");
                }
            }
            self.inner
                .windows
                .lock()
                .unwrap()
                .get(label)
                .map(|w| WindowProbe {
                    label: w.label.clone(),
                    page: w.page,
                    title: w.title.clone(),
                    visible: w.visible,
                    focused: w.focused,
                    minimized: w.minimized,
                })
        }

        fn list_window_labels(&self) -> Vec<String> {
            self.inner.windows.lock().unwrap().keys().cloned().collect()
        }

        fn dispatch_preflight_event(
            &self,
            label: &str,
            detail: &ClosePreflightEventDetail,
        ) -> Result<(), String> {
            if !self.has_window(label) {
                return Err(format!("window {label} is not open"));
            }
            let js = close_preflight::build_preflight_eval_js(detail)?;
            let parsed: ClosePreflightEventDetail = round_trip_eval_json(&js)?;
            self.inner
                .dispatched_preflight
                .lock()
                .unwrap()
                .push((label.to_string(), parsed.clone()));
            self.inner.dispatched_events.lock().unwrap().push((
                label.to_string(),
                DispatchedEvent::Preflight(parsed.clone()),
            ));
            let handler = self.inner.on_preflight.lock().unwrap().clone();
            if let Some(handler) = handler {
                handler(self, label, &parsed)
            } else {
                Ok(())
            }
        }

        fn dispatch_finalize_event(
            &self,
            label: &str,
            detail: &ClosePreflightFinalizeDetail,
        ) -> Result<(), String> {
            if !self.has_window(label) {
                return Err(format!("window {label} is not open"));
            }
            let js = close_preflight::build_finalize_eval_js(detail)?;
            let parsed: ClosePreflightFinalizeDetail = round_trip_eval_json(&js)?;
            self.inner
                .dispatched_finalize
                .lock()
                .unwrap()
                .push((label.to_string(), parsed.clone()));
            self.inner
                .dispatched_events
                .lock()
                .unwrap()
                .push((label.to_string(), DispatchedEvent::Finalize(parsed.clone())));
            let handler = self.inner.on_finalize.lock().unwrap().clone();
            if let Some(handler) = handler {
                handler(self, label, &parsed)
            } else {
                Ok(())
            }
        }

        fn hide_launcher_and_focus(&self, label: &str) {
            self.inner
                .focused_labels
                .lock()
                .unwrap()
                .push(label.to_string());
        }

        fn prompt_single_window_unverified(
            &self,
            _parent_label: Option<&str>,
            title: &str,
            window_title: &str,
            reason: &str,
            active_transfer: ActiveTransferKind,
            confirm_label: &str,
        ) -> impl Future<Output = UnconfirmedCloseChoice> + Send + 'static {
            let driver = self.clone();
            let body = close_preflight::format_single_window_unverified_prompt(
                window_title,
                reason,
                active_transfer,
            );
            self.inner.single_prompt_bodies.lock().unwrap().push((
                title.to_string(),
                body,
                confirm_label.to_string(),
            ));
            let window_title = window_title.to_string();
            let reason = reason.to_string();
            async move {
                let hook = driver.inner.single_prompt_hook.lock().unwrap().clone();
                if let Some(hook) = hook {
                    return hook(&driver, &window_title, &reason);
                }
                driver
                    .inner
                    .single_prompt_choices
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(UnconfirmedCloseChoice::KeepEditing)
            }
        }

        fn prompt_multi_window_unconfirmed(
            &self,
            parent_label: Option<&str>,
            _title: &str,
            summary: &MultiWindowPromptSummary,
            _confirm_label: &str,
        ) -> impl Future<Output = UnconfirmedCloseChoice> + Send + 'static {
            let driver = self.clone();
            self.inner
                .multi_prompt_parents
                .lock()
                .unwrap()
                .push(parent_label.map(str::to_string));
            let summary = summary.clone();
            async move {
                let hook = driver.inner.multi_prompt_hook.lock().unwrap().clone();
                if let Some(hook) = hook {
                    return hook(&driver, &summary);
                }
                driver
                    .inner
                    .multi_prompt_choices
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(UnconfirmedCloseChoice::KeepEditing)
            }
        }

        fn close_window_graceful(&self, label: &str) -> Result<(), String> {
            let auto_destroy = {
                let windows = self.inner.windows.lock().unwrap();
                let Some(win) = windows.get(label) else {
                    return Err(format!("window {label} is not open"));
                };
                win.auto_destroy_on_close
            };
            self.inner
                .graceful_closes
                .lock()
                .unwrap()
                .push(label.to_string());
            if auto_destroy {
                self.remove_window_and_notify_destroyed(label);
            }
            Ok(())
        }

        fn destroy_window(&self, label: &str) -> Result<(), String> {
            if !self.has_window(label) {
                return Err(format!("window {label} is not open"));
            }
            if let Some(error) = self.inner.destroy_errors.lock().unwrap().get(label) {
                return Err(error.clone());
            }
            self.inner
                .destroyed_windows
                .lock()
                .unwrap()
                .push(label.to_string());
            self.remove_window_and_notify_destroyed(label);
            Ok(())
        }

        fn reload_in_page(&self, label: &str) -> Result<(), String> {
            if !self.has_window(label) {
                return Err(format!("window {label} is not open"));
            }
            if let Some(err) = self.inner.reload_in_page_error.lock().unwrap().clone() {
                return Err(err);
            }
            self.inner
                .reloaded_in_page
                .lock()
                .unwrap()
                .push(label.to_string());
            self.inner
                .state
                .close_preflight
                .registry
                .on_navigation_dispatched(label, None);
            Ok(())
        }
    }

    impl crate::native_close::NativeCloseView for ScriptedDesktopDriver {
        fn shown_windows(&self, state: &AppState) -> Vec<String> {
            self.assert_on_main("NativeCloseView::shown_windows");
            self.shown_labels_excluding(&last_window::put_away(state))
        }

        fn page_reading(&self, label: &str) -> Option<serve::PageReading> {
            self.inner.page_readings.lock().unwrap().get(label).copied()
        }
    }

    impl crate::native_close::NativeCloseHost for ScriptedDesktopDriver {
        fn commit_window_close(
            &self,
            _state: &Arc<AppState>,
            label: &str,
            page: serve::PageReading,
            surface: crate::native_close::SurfaceClose,
        ) -> Result<crate::native_close::WindowCloseOutcome, String> {
            self.assert_on_main("NativeCloseHost::commit_window_close");
            if let Some(refusal) = self.inner.window_close_refusals.lock().unwrap().get(label) {
                return refusal.clone();
            }
            self.inner
                .committed_window_closes
                .lock()
                .unwrap()
                .push((label.to_string(), page));
            // The close committed with the record step; a surface that then
            // stayed up is the host's to log.
            let _ = match surface {
                crate::native_close::SurfaceClose::Graceful => self.close_window_graceful(label),
                crate::native_close::SurfaceClose::Destroy => self.destroy_window(label),
            };
            Ok(crate::native_close::WindowCloseOutcome::Committed)
        }

        fn remote_close(
            &self,
            _state: &Arc<AppState>,
            bound: &crate::native_close::BoundRemoteClose,
        ) -> impl Future<Output = crate::native_close::RemoteClose> + Send {
            self.inner.remote_closes.lock().unwrap().push((
                bound.devserver_id.clone(),
                bound.record.window_id.clone(),
                bound.exit.is_some(),
            ));
            let hook = self.inner.remote_close_hook.lock().unwrap().clone();
            let outcome = match hook {
                Some(hook) => hook(&bound.devserver_id, &bound.record, bound.exit.is_some()),
                None => crate::native_close::RemoteClose::Committed,
            };
            async move { outcome }
        }

        fn close_control_window(
            &self,
            state: &Arc<AppState>,
            devserver_id: String,
            reservation: last_window::CloseSetReservation,
            guard: crate::ControlTerminalReapGuard,
        ) -> impl Future<Output = Result<(), String>> + Send {
            let driver = self.clone();
            let state = Arc::clone(state);
            async move {
                crate::close_control_window_natively(
                    &driver,
                    &state,
                    devserver_id,
                    reservation,
                    guard,
                )
                .await
            }
        }

        fn quit_after_close(&self) {
            self.inner.quits_after_close.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl DesktopActionHost for ScriptedDesktopDriver {
        fn resolve_window_label(&self, id: &str) -> String {
            if self.has_window(id) {
                return id.to_string();
            }
            let suffix = format!("::{id}");
            let mut matches: Vec<String> = self
                .list_window_labels()
                .into_iter()
                .filter(|label| label.ends_with(&suffix))
                .collect();
            matches.sort();
            if matches.len() == 1 {
                return matches.pop().unwrap();
            }
            if id.contains("::") || id.starts_with("control-terminal-") {
                id.to_string()
            } else {
                format!("local::{id}")
            }
        }

        fn last_window_check(
            &self,
            state: &AppState,
            label: &str,
            gesture: last_window::Gesture,
        ) -> Result<(), String> {
            self.assert_on_main("DesktopActionHost::last_window_check");
            let gone = {
                let gate = state
                    .last_window_gate
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                last_window::put_away_with_pending(state, &gate)
            };
            let shown = self.shown_labels_excluding(&gone);
            last_window::check_with_shown(&shown, state, label, gesture)
        }

        fn last_window_reserve(
            &self,
            state: &AppState,
            label: &str,
            gesture: last_window::Gesture,
        ) -> Result<(Option<last_window::Reading>, last_window::CloseReservation), String> {
            self.assert_on_main("DesktopActionHost::last_window_reserve");
            let buried = last_window::put_away(state);
            let shown = self.shown_labels_excluding(&buried);
            last_window::reserve_with_shown(
                &shown,
                &buried,
                state,
                &state.last_window_gate,
                label,
                gesture,
            )
        }

        fn last_window_check_set(
            &self,
            state: &AppState,
            labels: &[String],
            gesture: last_window::Gesture,
        ) -> Result<(), String> {
            self.assert_on_main("DesktopActionHost::last_window_check_set");
            let buried = last_window::put_away(state);
            let shown = self.shown_labels_excluding(&buried);
            last_window::check_set_with_shown(&shown, state, labels, gesture)
        }

        fn last_window_reserve_set(
            &self,
            state: &AppState,
            labels: &[String],
            gesture: last_window::Gesture,
        ) -> Result<
            (
                Option<last_window::Reading>,
                last_window::CloseSetReservation,
            ),
            String,
        > {
            self.assert_on_main("DesktopActionHost::last_window_reserve_set");
            let buried = last_window::put_away(state);
            let shown = self.shown_labels_excluding(&buried);
            last_window::reserve_set_with_shown(
                &shown,
                &buried,
                state,
                &state.last_window_gate,
                labels,
                gesture,
            )
        }

        fn last_shown_tmux_connection(
            &self,
            state: &AppState,
            label: &str,
        ) -> Option<(String, String)> {
            self.assert_on_main("DesktopActionHost::last_shown_tmux_connection");
            crate::last_shown_tmux_connection_for_window(self, state, label)
        }

        fn bury_window_now(&self, state: &Arc<AppState>, label: &str) {
            let title = self
                .inner
                .windows
                .lock()
                .unwrap()
                .get(label)
                .map(|w| w.title.clone())
                .unwrap_or_else(|| label.to_string());
            if label.starts_with("control-terminal-") {
                if let Some(win) = self.inner.windows.lock().unwrap().get_mut(label) {
                    win.visible = false;
                }
            }
            self.inner
                .buried_labels
                .lock()
                .unwrap()
                .push(label.to_string());
            serve::bury_window_state(state, label, &title);
        }

        fn hide_window_in_place(&self, state: &AppState, label: &str) {
            let title = self
                .inner
                .windows
                .lock()
                .unwrap()
                .get(label)
                .map(|w| w.title.clone())
                .unwrap_or_else(|| label.to_string());
            if let Some(win) = self.inner.windows.lock().unwrap().get_mut(label) {
                win.visible = false;
            }
            state.bury_window(label, &title);
            self.inner
                .hidden_in_place
                .lock()
                .unwrap()
                .push(label.to_string());
        }

        fn hide_control_terminal_in_place(
            &self,
            state: &AppState,
            label: &str,
        ) -> Result<(), String> {
            if !self.has_window(label) {
                return Ok(());
            }
            self.last_window_check(state, label, last_window::Gesture::Hide)?;
            let title = self
                .inner
                .windows
                .lock()
                .unwrap()
                .get(label)
                .map(|w| w.title.clone())
                .unwrap_or_else(|| label.to_string());
            if let Some(win) = self.inner.windows.lock().unwrap().get_mut(label) {
                win.visible = false;
            }
            state.bury_window(label, &title);
            self.inner
                .hidden_control_terminals
                .lock()
                .unwrap()
                .push(label.to_string());
            Ok(())
        }

        fn prompt_confirm(
            &self,
            title: &str,
            message: &str,
            _default_label: &str,
            _secondary_label: &str,
        ) -> impl Future<Output = bool> + Send {
            let driver = self.clone();
            let title = title.to_string();
            let message = message.to_string();
            async move {
                let hook = driver.inner.confirm_hook.lock().unwrap().clone();
                if let Some(hook) = hook {
                    return hook(&driver, &title, &message);
                }
                driver
                    .inner
                    .confirm_choices
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(false)
            }
        }

        fn show_warning(&self, title: &str, message: &str) -> impl Future<Output = ()> + Send {
            self.inner
                .warnings
                .lock()
                .unwrap()
                .push((title.to_string(), message.to_string()));
            std::future::ready(())
        }

        fn restore_update_ready_ui(
            &self,
            state: &Arc<AppState>,
            version: &str,
        ) -> impl Future<Output = ()> + Send {
            let driver = self.clone();
            let state = Arc::clone(state);
            let version = version.to_string();
            async move {
                driver
                    .inner
                    .restored_update_ui
                    .lock()
                    .unwrap()
                    .push(version.clone());
                crate::restore_update_ready_ui_with(&driver, &state, &version).await;
            }
        }

        fn present_launcher_for_attention(
            &self,
        ) -> impl Future<Output = crate::LauncherPresentation> + Send {
            let driver = self.clone();
            async move {
                driver
                    .inner
                    .presentation_calls
                    .fetch_add(1, Ordering::SeqCst);
                let has_visible_host = driver
                    .on_main({
                        let drv = driver.clone();
                        move || {
                            drv.list_window_labels().into_iter().any(|label| {
                                crate::launcher_panel::can_host_panel(&label)
                                    && drv.probe_window(&label).is_some_and(|p| p.visible)
                            })
                        }
                    })
                    .await
                    .unwrap_or(false);
                if !has_visible_host {
                    return crate::LauncherPresentation::NoHost;
                }
                let attention = driver.inner.attention.lock().unwrap().clone();
                if let Some(attention) = attention {
                    return attention().await;
                }
                let scripted = driver.inner.presentations.lock().unwrap().pop_front();
                let presentation = match scripted {
                    None => crate::LauncherPresentation::Listening,
                    Some(ScriptedPresentation::Now(presentation)) => presentation,
                    Some(ScriptedPresentation::Held(outcome)) => outcome
                        .await
                        .unwrap_or(crate::LauncherPresentation::ShowFailed),
                };
                if presentation == crate::LauncherPresentation::Listening {
                    run_on_scripted_main(|| {
                        let state = driver.state();
                        crate::replay_pending_update_ui_on_launcher_shown(state, |replay| {
                            driver.emit_update_ui_replay(state, replay);
                            true
                        });
                    });
                }
                presentation
            }
        }

        fn notify_host_event(&self, _state: &AppState, event: HostNotice) {
            self.inner.notices.lock().unwrap().push(event);
        }

        fn discard_remote_window(
            &self,
            state: &AppState,
            target: &RemoteCloseTarget,
            policy: chan_server::CloseOpPolicy,
        ) -> impl Future<Output = Result<chan_server::CloseOutcome, String>> + Send {
            self.inner.remote_discards.lock().unwrap().push((
                target.devserver_id.clone(),
                target.bare_id.clone(),
                target.conn_gen,
                policy,
            ));
            let hook = self.inner.remote_discard_hook.lock().unwrap().clone();
            let driver = self.clone();
            let target_owned = target.clone();
            async move {
                if let Some(hook) = hook {
                    hook(&driver, state, &target_owned, policy)
                } else {
                    crate::discard_devserver_window_exact(state, &target_owned, policy).await
                }
            }
        }

        fn tmux_request_rpc(
            &self,
            state: &AppState,
            library_id: &str,
            connection: &str,
            request: chan_server::TmuxRequest,
            expected_devserver: Option<(&str, u64)>,
        ) -> impl Future<Output = Result<(), String>> + Send {
            let expected_owned = expected_devserver.map(|(ds, gen)| (ds.to_string(), gen));
            self.inner.tmux_requests.lock().unwrap().push((
                library_id.to_string(),
                connection.to_string(),
                request.clone(),
                expected_owned.clone(),
            ));
            let driver = self.clone();
            let library_id = library_id.to_string();
            let connection = connection.to_string();
            async move {
                let expected_ref = expected_owned.as_ref().map(|(ds, gen)| (ds.as_str(), *gen));
                if matches!(request, chan_server::TmuxRequest::Detach) {
                    driver.inner.tmux_detaches.lock().unwrap().push((
                        library_id.clone(),
                        connection.clone(),
                        expected_owned.clone(),
                    ));
                    let hook = driver.inner.tmux_detach_hook.lock().unwrap().clone();
                    return if let Some(hook) = hook {
                        hook(state, &library_id, &connection, expected_ref)
                    } else {
                        crate::execute_tmux_detach_rpc(
                            state,
                            &library_id,
                            &connection,
                            expected_ref,
                        )
                        .await
                    };
                }
                let hook = driver.inner.tmux_request_hook.lock().unwrap().clone();
                if let Some(hook) = hook {
                    hook(state, &library_id, &connection, request, expected_ref)
                } else {
                    crate::execute_tmux_request_rpc(
                        state,
                        &library_id,
                        &connection,
                        request,
                        expected_ref,
                    )
                    .await
                }
            }
        }

        fn reap_control_terminal_ui(
            &self,
            state: &AppState,
            id: &str,
        ) -> impl Future<Output = ()> + Send {
            let label = serve::control_terminal_label(id);
            let _ = self.destroy_window(&label);
            state.remove_buried(&label);
            state
                .control_terminal_runs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(id);
            self.inner
                .reaped_control_terminals
                .lock()
                .unwrap()
                .push(id.to_string());
            let embedded = state.embedded();
            async move {
                if let Some(embedded) = embedded {
                    embedded.reap_control_window(&label).await;
                }
            }
        }

        fn cascade_gateway_disconnect(
            &self,
            state: &Arc<AppState>,
            id: &str,
            reason: gateway::CascadeReason,
        ) -> impl Future<Output = ()> + Send {
            self.inner
                .cascaded_gateways
                .lock()
                .unwrap()
                .push((id.to_string(), reason));
            let state = Arc::clone(state);
            let id = id.to_string();
            async move {
                gateway::cascade_disconnect_with_notify(&state, &id, reason, || {
                    if let Some(embedded) = state.embedded() {
                        embedded.signal_library_change();
                    }
                })
                .await;
            }
        }

        fn refresh_launcher(&self, state: &AppState) {
            if let Some(embedded) = state.embedded() {
                embedded.signal_library_change();
            }
            self.inner.launcher_refreshes.fetch_add(1, Ordering::SeqCst);
        }

        fn close_all_launchers_on_main(&self) {
            self.inner.launchers_closed.fetch_add(1, Ordering::SeqCst);
        }

        fn register_webview2_windows_on_main(&self, _state: &AppState) {}

        fn retire_webview2_tokens_on_main(&self, state: &AppState, retain_running: bool) {
            let mut map = self.inner.webview2_subscriptions.lock().unwrap();
            if retain_running {
                let settled = state
                    .close_preflight
                    .webview2
                    .settled_token_keys(map.keys().copied());
                for key in settled {
                    map.remove(&key);
                }
            } else {
                map.clear();
            }
        }

        fn stop_all_embedded(&self, state: &AppState) -> impl Future<Output = ()> + Send {
            self.inner.embedded_stopped.fetch_add(1, Ordering::SeqCst);
            serve::stop_all(state)
        }

        fn run_terminal_shutdown_action(
            &self,
            _state: &Arc<AppState>,
            action: ShutdownTargetAction,
            _explicit: Option<ShutdownAction>,
        ) {
            self.inner
                .terminal_shutdown_actions
                .lock()
                .unwrap()
                .push(action);
        }
    }
}

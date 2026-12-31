//! Shared mobile runtime for the iOS and Android app crates.
//!
//! This crate owns the single-WebView loopback launcher, gateway and devserver flows, WireGuard transport, OAuth settlement, and IPC. Platform crates supply their Tauri context, ACL resources, and native adapters.

// Test-only fixtures cover cross-module behavior and leave some helpers unused.
#![cfg_attr(test, allow(dead_code))]

pub(crate) mod auth;
mod boot;
pub(crate) mod close_preflight;
pub(crate) mod config;
pub(crate) mod connection_health;
pub(crate) mod devserver;
#[cfg(any(target_os = "ios", test))]
pub(crate) mod downloads;
pub(crate) mod embedded;
mod external_open;
pub(crate) mod gateway;
pub mod ios_proxy_floor;

pub(crate) mod last_window;
pub(crate) mod mobile_auth;
mod proxy_cache;
pub use proxy_cache::download_proxy;
pub(crate) mod native_transfer;
mod navigation;
mod platform;
pub(crate) mod revtunnel;
pub mod runtime_capability;
pub(crate) mod serve;
pub(crate) mod state;
pub(crate) mod terminal_opacity;
#[cfg(feature = "diagnostic-log")]
pub(crate) mod timing;
pub(crate) mod webview_cache;
pub(crate) mod window_feed;
pub(crate) mod window_ops;
pub(crate) mod wireguard;
pub(crate) mod wireguard_keys;

pub use auth::StoredPat;
pub use auth::{
    constant_time_state_equal, mobile_pat_label, pkce_s256_challenge, signin_attempt_is_current,
};
pub use boot::run;
pub use chan_wireguard::{ProxyClient, WebViewProof};
pub use close_preflight::{
    on_android_activity_destroyed, on_android_commit_visible, on_android_main_frame_error,
    on_android_page_finished, on_android_page_started, on_android_webview_attached,
    request_back_to_computers, settle_back_confirm, MobileLeaveOutcome,
};
pub use gateway::GatewayAttempt;
pub use mobile_auth::{
    complete_mobile_foreground_resume, foreground_resume_ticket, mobile_callback_action,
    mobile_callback_query, settle_mobile_outcome, suspend_mobile, MobileAuthOutcome,
    MobileCallbackAction, ResumeOutcome, ResumeTicket, MOBILE_CALLBACK_SCHEME, MOBILE_REDIRECT_URI,
};
pub use platform::MobilePlatform;
pub(crate) use state::{AppState, DevserverFeed};
pub use wireguard::AccessGuard;

/// Lock native cookie writes for one origin when no WireGuard guard applies.
/// The caller owns the guard until the native completion callback finishes.
pub fn cookie_writer_for_origin<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    origin: &str,
) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
    let state = app
        .try_state::<Arc<AppState>>()
        .ok_or("gateway cookie state is unavailable")?;
    state.cookie_writer(origin)
}

use std::sync::Arc;

use tauri::Manager;

/// Fallback build identifier when no native platform is installed. Platform
/// crates stamp and log their own identifier; the version alone cannot
/// distinguish a pre-release build from the preceding release bundle.
pub(crate) const CHAN_IOS_BUILD_ID: &str = match option_env!("CHAN_IOS_BUILD_ID") {
    Some(id) => id,
    None => "unknown",
};

/// Error marker for native access that requires an explicit trust grant.
pub(crate) const NATIVE_TRUST_REQUIRED: &str = "native_trust_required";

/// Process-wide tracing: `CHAN_LOG` wins, else warnings everywhere and info
/// from the shared and platform crates, to stderr (the platform console).
fn default_log_filter() -> tracing_subscriber::EnvFilter {
    #[cfg(feature = "diagnostic-log")]
    return tracing_subscriber::EnvFilter::new(
        "warn,chan_mobile=info,app=info,chan_android=info,chan_wireguard::proxy=info,chan_wireguard::wake=info",
    );
    #[cfg(not(feature = "diagnostic-log"))]
    tracing_subscriber::EnvFilter::new("warn,chan_mobile=info,app=info,chan_android=info")
}

pub(crate) fn init_tracing() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("CHAN_LOG")
                .unwrap_or_else(|_| default_log_filter()),
        )
        .with_writer(std::io::stderr)
        .init();
}

const TMUX_NEW_WINDOW_DISPATCH_JS: &str =
    "window.dispatchEvent(new CustomEvent('chan:command', { detail: { name: 'app.tmux.newWindow' } }));";

/// The one IPC command table for the single webview. The ACL in
/// `capabilities/` and [`runtime_capability`] grants exactly these names
/// to `"main"` on the origins that may call them; keep them in step.
pub(crate) fn app_invoke_handler(
) -> impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static {
    tauri::generate_handler![
        // The app's terminal background opacity: a page reads it at load
        // and the Settings slider writes it; later changes reach the
        // webview as the terminal_opacity::EVENT event.
        terminal_opacity::terminal_background_opacity,
        terminal_opacity::set_terminal_background_opacity,
        // Back to Computers on the single-webview build: re-navigates
        // to the loopback launcher URL.
        mobile_auth::mobile_back_to_computers,
        mobile_auth::mobile_recover_connection,
        reload_window,
        // The gateway CSRF token a tenant page presents on its
        // management calls.
        devserver::gateway_csrf_token,
        // Single-webview workspace-app commands.
        native_vocabulary,
        close_preflight::close_preflight_register,
        close_preflight::close_preflight_ack,
        close_preflight::close_preflight_report,
        close_preflight::close_preflight_finalized,
        open_external_url,
        close_window_refusal,
        request_close_window,
        focus_library_window,
        create_library_window,
        open_new_window,
        toggle_launcher_panel,
        show_computers_for_window,
        reconnect_devserver_for_window,
        abandon_devserver_for_window,
        // Loopback-only delivery trigger for pending Computers card focus.
        mobile_deliver_pending_show_card,
        // `cs tunnel`: a listener on the phone's loopback, the page's list
        // of its devserver's tunnels, and the native view one opens in.
        revtunnel::open_reverse_tunnel,
        revtunnel::list_reverse_tunnels,
        revtunnel::open_reverse_tunnel_view,
    ]
}

/// Same page ignoring query and fragment, so a launcher showing its bearer
/// token still reads as home.
pub(crate) fn same_page(left: &url::Url, right: &url::Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port() == right.port()
        && left.path() == right.path()
}

/// Reload through the native WebView so a stalled page need not fetch its
/// own reload script before the request reaches the repaired listener.
#[tauri::command]
async fn reload_window<R: tauri::Runtime>(
    window: tauri::WebviewWindow<R>,
    state: tauri::State<'_, Arc<AppState>>,
    token_stored: Option<bool>,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    let _ = token_stored;
    reload_window_impl(&window, state.inner()).await
}

fn staged_meta_for_remote_reload(
    state: &AppState,
    current: &url::Url,
    prepared_commit: Option<close_preflight::PreparedMobileCommit>,
) -> state::StagedNavigationMeta {
    let exact_origin = navigation::http_origin(current);
    let last_remote_origin = state
        .last_remote_origin_snapshot()
        .filter(|(origin, _)| exact_origin.as_deref() == Some(origin.as_str()));
    let target_selected_wireguard = state.selected_wireguard_snapshot().and_then(|selected| {
        let id = selected.id.clone();
        last_remote_origin
            .as_ref()
            .filter(|(_, remote_id)| remote_id == &id)
            .map(|(origin, _)| state::StagedWireguardSelection {
                id: id.clone(),
                origin: origin.clone(),
                generation: state.native_policy_generation(&id),
            })
    });
    let target_transport_seed = last_remote_origin.as_ref().map(|(origin, id)| {
        let proxy_generation = state
            .gateway_manager
            .fabric
            .get()
            .map_or(0, |fabric| fabric.proxy_listener_generation());
        if let Some((gateway_id, _, _)) = gateway::parse_synthesized_id(id) {
            let ingress_instance = state
                .gateway_manager
                .fabric
                .get()
                .and_then(|fabric| fabric.target_ingress_instance(&gateway_id, origin));
            state::PageTransportSeed {
                origin: origin.clone(),
                target: state::PageTransportTarget::Gateway { gateway_id },
                proxy_generation,
                ingress_instance,
            }
        } else {
            state::PageTransportSeed {
                origin: origin.clone(),
                target: state::PageTransportTarget::Direct {
                    devserver_id: id.clone(),
                },
                proxy_generation,
                ingress_instance: None,
            }
        }
    });
    state::StagedNavigationMeta {
        target_selected_wireguard,
        target_last_remote_origin: last_remote_origin,
        target_computers_error_page: false,
        target_transport_seed,
        pending_show_card: None,
        prepared_commit,
        departure_tx: None,
    }
}

async fn reload_window_impl<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &Arc<AppState>,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    if window.label() != "main" {
        return Err("mobile reload requires the main window".into());
    }
    let (committed_url, ticket) = state.capture_committed_url_and_ticket();
    let current = match committed_url {
        Some(url) => url,
        None => window
            .url()
            .map_err(|error| format!("reading window URL: {error}"))?,
    };
    {
        let last = state.last_reload.lock().unwrap_or_else(|e| e.into_inner());
        if last.as_ref().is_some_and(|(url, at)| {
            same_page(url, &current) && at.elapsed() < std::time::Duration::from_secs(2)
        }) {
            return Err("mobile reload was requested too recently".into());
        }
    }
    let launcher = is_loopback_launcher_page(state, &current);
    // Run close preflight BEFORE any recovery or listener prep so a cancelled
    // or refused reload causes zero recovery side effects and leaves
    // `last_reload` unstamped.
    let (approved, is_legacy_boot_ipc) = match close_preflight::run_mobile_leave_preflight(
        state,
        window,
        ticket.page_generation,
        close_preflight::ClosePreflightAction::Reload,
        close_preflight::NORMAL_DRAIN_MS,
        close_preflight::ActiveTransferKind::None,
        true,
    )
    .await
    {
        close_preflight::MobilePreflightDecision::Cancel { reason } => {
            return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
        }
        close_preflight::MobilePreflightDecision::Bypass { is_legacy_boot_ipc } => {
            (None, is_legacy_boot_ipc)
        }
        close_preflight::MobilePreflightDecision::ProceedUnverified => (None, false),
        close_preflight::MobilePreflightDecision::Proceed(approved) => (Some(approved), false),
    };

    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }

    if launcher {
        ensure_computers_listener(window, state).await?;
    } else if !is_legacy_boot_ipc {
        // LegacyBootIpc SPAs already ran `mobile_recover_connection` before
        // invoking `reload_window`; current SPAs rely on the host to recover
        // unfrozen after preflight clears without parking the mounted editor on
        // failure.
        let matches_remote_origin = navigation::http_origin(&current).is_some_and(|origin| {
            state
                .last_remote_origin_snapshot()
                .is_some_and(|(known, _)| known == origin)
        });
        if matches_remote_origin {
            mobile_auth::mobile_recover_connection_internal(
                window.app_handle(),
                window,
                state,
                false,
            )
            .await?;
        }
    }

    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }

    {
        let last = state.last_reload.lock().unwrap_or_else(|e| e.into_inner());
        if last.as_ref().is_some_and(|(url, at)| {
            same_page(url, &current) && at.elapsed() < std::time::Duration::from_secs(2)
        }) {
            return Err("mobile reload was requested too recently".into());
        }
    }

    let prepared = if let Some(approved) = approved {
        match close_preflight::run_mobile_commit_prepare(
            state,
            window,
            approved,
            close_preflight::ActiveTransferKind::None,
        )
        .await
        {
            close_preflight::MobileCommitPrepareOutcome::Ready(prepared) => Some(prepared),
            close_preflight::MobileCommitPrepareOutcome::Aborted { reason } => {
                return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
            }
        }
    } else {
        None
    };

    let target = if launcher {
        mobile_auth::mobile_launcher_url(state)?
    } else {
        current.clone()
    };
    let meta = if launcher {
        state::StagedNavigationMeta {
            prepared_commit: prepared,
            ..Default::default()
        }
    } else {
        staged_meta_for_remote_reload(state, &current, prepared)
    };
    match navigate_main_async(
        window.app_handle(),
        window,
        state,
        target,
        state::NavigationClaim::Exact(ticket),
        meta,
        None,
    )
    .await
    {
        Ok(_dispatch_id) => {
            *state.last_reload.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((current, std::time::Instant::now()));
            Ok(close_preflight::MobileLeaveOutcome::Navigated)
        }
        Err(error) if error.contains("superseded") || error.contains("commit gate refused") => {
            Ok(close_preflight::MobileLeaveOutcome::stayed(error))
        }
        Err(error) => Err(format!("reloading window: {error}")),
    }
}

/// Return the main WebView to the local launcher for a platform Back gesture.
/// Safe to call from Android's Java UI thread: delegates to the preflight-aware
/// Back coordinator using committed state without touching the WebView URL
/// getter.
pub fn back_to_computers<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    close_preflight::request_back_to_computers(app);
}

/// Whether the main WebView may load `url`: an exact native page, a page on
/// an origin the navigation list holds, or an embed frame. A platform guard
/// asks this about loads the navigation filter is not asked about, and
/// blocks the load on `false`, which is also the answer while the app's state
/// does not exist yet. Safe on any thread, Chromium's request thread and the
/// UI thread included: it takes short state locks and never asks the WebView
/// anything.
pub fn main_url_allowed(url: &str) -> bool {
    let Some(app) = mobile_auth::mobile_app_handle() else {
        return false;
    };
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return false;
    };
    navigation::main_url_allowed(&state, url)
}

/// Whether `url` is a home page of the main WebView: the launcher on its
/// proved origin, or the native Computers page. A platform clears the
/// WebView's history there, so no retired page stays a Back step away.
/// `false` while the app's state does not exist yet; safe on any thread.
pub fn main_is_home(url: &str) -> bool {
    let Some(app) = mobile_auth::mobile_app_handle() else {
        return false;
    };
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return false;
    };
    url::Url::parse(url).is_ok_and(|url| navigation::main_is_home(&state, &url))
}

/// Whether the recorded main URL names this process's local launcher.
/// Missing state, window, or recorded URL is an error so a platform Back
/// handler never mistakes a failed lookup for a reason to background the app.
/// This may run synchronously on Android's Java UI thread: it only takes a
/// short state lock and never asks the WebView event loop for its URL.
pub fn main_is_launcher<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<bool, String> {
    let state = app
        .try_state::<Arc<AppState>>()
        .ok_or("mobile platform state is unavailable")?;
    app.get_webview_window("main")
        .ok_or("main WebView is unavailable")?;
    recorded_main_is_launcher(&state)
}

/// Whether the committed page on `"main"` is the loopback launcher.
fn recorded_main_is_launcher(state: &AppState) -> Result<bool, String> {
    let current = state
        .committed_url()
        .ok_or("main WebView URL is unavailable")?;
    let home = mobile_auth::mobile_launcher_url(state)?;
    Ok(same_page(&current, &home))
}

/// Failure modes for [`dispatch_on_main_thread_cancellable`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DispatchUiError {
    ScheduleFailed(String),
    Dropped,
    TimedOut,
}

impl std::fmt::Display for DispatchUiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ScheduleFailed(err) => f.write_str(err),
            Self::Dropped => f.write_str("UI-thread task dropped before replying"),
            Self::TimedOut => f.write_str("UI-thread dispatch timed out"),
        }
    }
}

/// Schedule `work` to run once on Tauri's main UI thread with atomic
/// `PENDING / RUNNING / CANCELLED` cancellation on timeout.
///
/// If `timeout` expires while the closure is still `PENDING`, it transitions
/// atomically to `CANCELLED` so the queued closure will never run. If the
/// closure has already entered `RUNNING`, timeout waits for its real outcome
/// instead of returning a false timeout alongside an executed UI turn.
pub(crate) async fn dispatch_on_main_thread_cancellable<R, T, F>(
    app: &tauri::AppHandle<R>,
    timeout: Option<std::time::Duration>,
    work: F,
) -> Result<T, DispatchUiError>
where
    R: tauri::Runtime,
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    const PENDING: u8 = 0;
    const RUNNING: u8 = 1;
    const CANCELLED: u8 = 2;

    let slot = Arc::new(std::sync::atomic::AtomicU8::new(PENDING));
    let ui_slot = Arc::clone(&slot);
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    #[cfg(test)]
    let after_running = app
        .try_state::<Arc<AppState>>()
        .and_then(|s| s.after_ui_running_hook.lock().unwrap().clone());
    let ui_closure = move || {
        if ui_slot
            .compare_exchange(
                PENDING,
                RUNNING,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }
        #[cfg(test)]
        if let Some(hook) = after_running {
            hook();
        }
        let value = work();
        let _ = tx.send(value);
    };

    #[cfg(test)]
    let scheduled = {
        let hook = app
            .try_state::<Arc<AppState>>()
            .and_then(|s| s.main_thread_dispatch_hook.lock().unwrap().clone());
        if let Some(hook) = hook {
            hook(Box::new(ui_closure))
        } else {
            app.run_on_main_thread(ui_closure)
                .map_err(|err| err.to_string())
        }
    };
    #[cfg(not(test))]
    let scheduled = app
        .run_on_main_thread(ui_closure)
        .map_err(|err| err.to_string());

    if let Err(err) = scheduled {
        return Err(DispatchUiError::ScheduleFailed(err));
    }

    match timeout {
        None => rx.await.map_err(|_| DispatchUiError::Dropped),
        Some(limit) => match tokio::time::timeout(limit, &mut rx).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(_)) => Err(DispatchUiError::Dropped),
            Err(_) => {
                if slot
                    .compare_exchange(
                        PENDING,
                        CANCELLED,
                        std::sync::atomic::Ordering::AcqRel,
                        std::sync::atomic::Ordering::Acquire,
                    )
                    .is_ok()
                {
                    Err(DispatchUiError::TimedOut)
                } else {
                    rx.await.map_err(|_| DispatchUiError::Dropped)
                }
            }
        },
    }
}

/// Dispatch [`navigate_main_on_ui_thread`] inside a single cancellable main-UI
/// turn, restoring any prepared close-preflight operation once if the UI turn
/// never ran.
pub(crate) async fn navigate_main_async<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    window: &tauri::WebviewWindow<R>,
    state: &Arc<AppState>,
    url: url::Url,
    claim: state::NavigationClaim,
    meta: state::StagedNavigationMeta,
    timeout: Option<std::time::Duration>,
) -> Result<u64, String> {
    let abort_restore = meta.prepared_commit.as_ref().map(|p| {
        (
            p.operation_id.clone(),
            p.document_id.clone(),
            p.committed_gen,
            p.native_incarnation,
        )
    });
    let app_for_ui = app.clone();
    let window_for_ui = window.clone();
    let state_for_ui = Arc::clone(state);
    match dispatch_on_main_thread_cancellable(app, timeout, move || {
        navigate_main_on_ui_thread(&app_for_ui, &window_for_ui, &state_for_ui, url, claim, meta)
    })
    .await
    {
        Ok(result) => result,
        Err(error) => {
            if let Some((op_id, doc_id, committed_gen, native_incarnation)) = abort_restore {
                close_preflight::restore_operation_if_same_document_unowned(
                    state,
                    window,
                    native_incarnation,
                    committed_gen,
                    &op_id,
                    &doc_id,
                );
            }
            Err(error.to_string())
        }
    }
}

/// Stage a pending navigation under `navigation_lock -> close_preflight`,
/// verify any prepared close-preflight commit gate, dispatch `window.navigate`
/// strictly outside all locks, and arm platform uncommitted-departure guards.
pub(crate) fn navigate_main_on_ui_thread<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
    url: url::Url,
    claim: state::NavigationClaim,
    meta: state::StagedNavigationMeta,
) -> Result<u64, String> {
    if let Some(ref prepared) = meta.prepared_commit {
        let gate_check =
            close_preflight::verify_mobile_commit_gate(prepared, std::time::Instant::now())
                .and_then(|()| {
                    if prepared.committed_gen != state.committed_gen()
                        || prepared.native_incarnation != state.native_incarnation()
                    {
                        Err("navigation_changed")
                    } else {
                        Ok(())
                    }
                });
        if let Err(reason) = gate_check {
            close_preflight::restore_operation_if_same_document_unowned(
                state,
                window,
                prepared.native_incarnation,
                prepared.committed_gen,
                &prepared.operation_id,
                &prepared.document_id,
            );
            return Err(format!("commit gate refused: {reason}"));
        }
    }

    let prepared_telemetry = meta.prepared_commit.clone();
    let has_departure_tx = meta.departure_tx.is_some();
    let is_launcher_target = is_loopback_launcher_page(state, &url);

    let staged =
        match close_preflight::stage_pending_navigation_core(state, url.clone(), claim, meta) {
            Ok(staged) => staged,
            Err(error) => {
                if let Some(ref prepared) = prepared_telemetry {
                    close_preflight::restore_operation_if_same_document_unowned(
                        state,
                        window,
                        prepared.native_incarnation,
                        prepared.committed_gen,
                        &prepared.operation_id,
                        &prepared.document_id,
                    );
                }
                return Err(error);
            }
        };

    if let Some(ref prepared) = prepared_telemetry {
        close_preflight::dispatch_commit_point_informational(window, prepared);
    }

    if let Err(error) = window.navigate(staged.dispatched_url.clone()) {
        fail_pending_navigation(app, state, staged.dispatch_id);
        return Err(error.to_string());
    }

    #[cfg(test)]
    let defer_commit = state.defer_mock_commit()
        || state
            .uncommitted_check_every_for_test
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
    #[cfg(test)]
    if !defer_commit {
        commit_navigation(app, state, &staged.dispatched_url, None);
        return Ok(staged.dispatch_id);
    }

    #[cfg(any(target_os = "ios", test))]
    {
        let left_remote = staged
            .committed_url
            .as_ref()
            .is_some_and(|committed| !is_loopback_launcher_page(state, committed));
        let should_watch = staged.left_listening_launcher
            || staged.has_recovery_ops
            || has_departure_tx
            || !is_launcher_target
            || left_remote;
        if should_watch {
            watch_uncommitted_navigation(app, window, staged.dispatch_id);
        }
    }
    #[cfg(not(any(target_os = "ios", test)))]
    let _ = (has_departure_tx, is_launcher_target);

    #[cfg(target_os = "android")]
    {
        if let Some(state_arc) = app.try_state::<Arc<AppState>>() {
            close_preflight::spawn_departure_bound(
                app.clone(),
                Arc::clone(state_arc.inner()),
                staged.dispatch_id,
            );
        }
    }
    #[cfg(test)]
    {
        let ios_watch_enabled = state
            .uncommitted_check_every_for_test
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if !ios_watch_enabled {
            if let Some(state_arc) = app.try_state::<Arc<AppState>>() {
                close_preflight::spawn_departure_bound(
                    app.clone(),
                    Arc::clone(state_arc.inner()),
                    staged.dispatch_id,
                );
            }
        }
    }

    Ok(staged.dispatch_id)
}

/// Promote a pending navigation (or an organic replacement) into
/// `CommittedDocumentState` once the WebView proves document replacement.
pub(crate) fn commit_navigation<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    committed_url: &url::Url,
    android_load_seq: Option<u64>,
) -> bool {
    let res = close_preflight::apply_commit_navigation_core(state, committed_url, android_load_seq);
    if res.off_list {
        let origin = navigation::http_origin(committed_url);
        tracing::warn!(
            scheme = committed_url.scheme(),
            origin = origin.as_deref(),
            "main committed a page off its list"
        );
        if let Some(window) = app.get_webview_window("main") {
            navigation::send_main_home(app, &window, state);
        }
    }
    if res.committed
        && committed_url.scheme() == "data"
        && *committed_url == computers_unavailable_url()
        && boot::launcher_ready(state)
    {
        // The listener proof and the native page commit can finish in either
        // order. The later one must see the other before it tries to reopen.
        mobile_auth::reopen_parked_launcher(app, state);
    }
    res.committed
}

/// Fail `failed_dispatch_id` if it is still pending. Restore the outgoing
/// document or finish evicting it when its connection has retired.
pub(crate) fn fail_pending_navigation<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    failed_dispatch_id: u64,
) -> bool {
    fail_pending_navigation_with_timeout(app, state, failed_dispatch_id, false)
}

/// Fail `failed_dispatch_id` if it is still pending, atomically marking
/// `timed_out_dispatch_id` under `navigation_lock -> close_preflight` when
/// `timed_out` is true.
pub(crate) fn fail_pending_navigation_with_timeout<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    failed_dispatch_id: u64,
    timed_out: bool,
) -> bool {
    let res = close_preflight::apply_fail_pending_navigation_core(
        app,
        state,
        failed_dispatch_id,
        timed_out,
    );
    if res.matched && res.left_listening_launcher {
        if let Some(window) = app.get_webview_window("main") {
            #[cfg(test)]
            state
                .delivery_evals
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(res.committed_gen);
            if let Err(error) = window.eval(launcher_delivery_script(res.committed_gen)) {
                tracing::warn!(%error, "proving the launcher again failed");
            }
        }
    }
    res.matched
}

/// Thin helper for tests and force-navigation call sites without staged
/// metadata.
#[cfg(test)]
pub(crate) fn navigate_main<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
    url: url::Url,
) -> Result<(), String> {
    navigate_main_on_ui_thread(
        window.app_handle(),
        window,
        state,
        url,
        state::NavigationClaim::Force,
        state::StagedNavigationMeta::default(),
    )
    .map(|_| ())
}

/// How often an uncommitted navigation on iOS is polled for provisional URL
/// revert. Its independent deadline also covers a blocked URL read.
#[cfg(any(target_os = "ios", test))]
#[cfg_attr(test, allow(dead_code))]
const UNCOMMITTED_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// Watch an uncommitted navigation on iOS for both departing launchers and
/// departing remote pages. Infers failure from a URL revert only when
/// `target_url` and `committed_url` differ ignoring token and fragment. Equal-target
/// reloads fail only on explicit error or watch expiry at the 150 s bound.
#[cfg(any(target_os = "ios", test))]
fn watch_uncommitted_navigation<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    window: &tauri::WebviewWindow<R>,
    dispatch_id: u64,
) {
    let Some(managed) = app.try_state::<Arc<AppState>>() else {
        return;
    };
    let state = Arc::clone(managed.inner());
    #[cfg(test)]
    let Some(every) = *state
        .uncommitted_check_every_for_test
        .lock()
        .unwrap_or_else(|e| e.into_inner())
    else {
        return;
    };
    #[cfg(not(test))]
    let every = UNCOMMITTED_CHECK_EVERY;

    let deadline =
        close_preflight::spawn_departure_bound(app.clone(), Arc::clone(&state), dispatch_id);
    let app = app.clone();
    let window = window.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            if tokio::time::Instant::now() >= deadline {
                return;
            }
            // Wry can block on a main-thread round trip indefinitely. Keep
            // even a single-worker runtime free to release the waiter.
            let app = app.clone();
            let window = window.clone();
            let state = Arc::clone(&state);
            let poll = tauri::async_runtime::spawn_blocking(move || {
                check_uncommitted_navigation(&app, &window, &state, dispatch_id, deadline)
            });
            if !matches!(poll.await, Ok(true)) {
                return;
            }
        }
    });
}

#[cfg(any(target_os = "ios", test))]
fn check_uncommitted_navigation<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
    dispatch_id: u64,
    deadline: tokio::time::Instant,
) -> bool {
    let (target_url, committed_url) = {
        let nav = state
            .navigation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(pending) = nav.pending.as_ref() else {
            return false;
        };
        if pending.dispatch_id != dispatch_id {
            return false;
        }
        (pending.target_url.clone(), nav.committed.url.clone())
    };
    #[cfg(test)]
    {
        let hook = state.uncommitted_url_hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }
    let Ok(observed_url) = window.url() else {
        return true;
    };
    if tokio::time::Instant::now() >= deadline {
        return false;
    }
    let reverted = committed_url.as_ref().is_some_and(|committed| {
        close_preflight::should_infer_url_revert(&target_url, committed, &observed_url)
    });
    if reverted {
        fail_pending_navigation(app, state, dispatch_id);
        return false;
    }
    true
}

/// The launcher's delivery script for page generation `generation`. It waits
/// for a FIFO-ordered event listen on the launcher so App.svelte's onMount
/// listeners (the notice listener, then the card listener) are active in
/// EventManager before it asks for the pending notices and card.
fn launcher_delivery_script(generation: u64) -> String {
    format!(
        r#"(function(){{
  var generation={generation};
  var deliver=function(){{
    var api=window.__TAURI__;
    var invoke=(api&&((api.core&&api.core.invoke)||api.invoke))||(window.__TAURI_INTERNALS__&&window.__TAURI_INTERNALS__.invoke);
    var listen=api&&api.event&&api.event.listen;
    if(!invoke)return;
    var ask=function(){{return invoke("mobile_deliver_pending_show_card",{{generation:generation}});}};
    if(listen){{
      listen("launcher-show-devserver-card",function(){{}}).then(function(u){{
        if(typeof u==="function")u();
        return ask();
      }},ask);
    }}else{{
      ask();
    }}
  }};
  if(document.readyState==="complete"){{deliver();}}
  else{{window.addEventListener("load",deliver,{{once:true}});}}
}})();"#
    )
}

/// Run the page hooks of `"main"`, for every page-load event boot hears.
///
/// On non-Android platforms (iOS `didCommitNavigation`), `Started` commits the
/// replacement. On Android, `NavigationGuard.kt` owns proven replacement via
/// `on_android_commit_visible` / `on_android_page_finished`, so `Started` is a
/// no-op here. A `Finished` event arriving while a newer navigation is pending
/// belongs to the outgoing page and gets no delivery script.
pub(crate) fn on_main_page_load<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    event: tauri::webview::PageLoadEvent,
    url: &url::Url,
) {
    if webview.label() != "main" {
        return;
    }
    let Some(state) = webview.try_state::<Arc<AppState>>() else {
        return;
    };
    if matches!(event, tauri::webview::PageLoadEvent::Started) {
        #[cfg(not(target_os = "android"))]
        {
            commit_navigation(webview.app_handle(), state.inner(), url, None);
        }
        return;
    }
    #[cfg(feature = "diagnostic-log")]
    let _timing = crate::timing::Span::new("webview.page_load.callback");
    if let Ok(platform) = state.platform() {
        platform.on_main_webview_ready();
    }
    if !navigation::main_may_show(&state, url) {
        let origin = navigation::http_origin(url);
        tracing::warn!(
            scheme = url.scheme(),
            origin = origin.as_deref(),
            "main finished loading a page off its list"
        );
        if let Some(window) = webview.app_handle().get_webview_window("main") {
            navigation::send_main_home(webview.app_handle(), &window, &state);
        }
        return;
    }
    let finished_generation = {
        #[cfg_attr(target_os = "android", allow(unused_mut))]
        let mut nav = state
            .navigation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if nav.pending.is_some() {
            return;
        }
        #[cfg(target_os = "android")]
        {
            if !nav.committed.url.as_ref().is_some_and(|committed| {
                close_preflight::same_url_ignoring_token_and_fragment(committed, url)
            }) {
                return;
            }
        }
        #[cfg(not(target_os = "android"))]
        {
            nav.committed.url = Some(url.clone());
        }
        nav.committed.committed_gen
    };
    let Ok(home) = mobile_auth::mobile_launcher_url(&state) else {
        return;
    };
    if !same_page(url, &home) {
        return;
    }
    #[cfg(test)]
    state
        .delivery_evals
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(finished_generation);
    if let Err(error) = webview.eval(launcher_delivery_script(finished_generation)) {
        tracing::warn!(%error, "scheduling the launcher's delivery failed");
    }
}

/// Minimum interval between automatic reloads triggered by WebContent process
/// termination, preventing tight reload storms if a page crashes on boot.
const WEB_CONTENT_TERMINATION_RELOAD_COOLDOWN: std::time::Duration =
    std::time::Duration::from_secs(2);

/// Maximum wait for a gateway WireGuard recovery worker while `"main"` has a
/// terminated WebContent process before falling back to the local Computers
/// launcher so the user is never stranded on a black screen.
#[cfg(not(test))]
const WEB_CONTENT_TERMINATION_GATEWAY_FALLBACK_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(3);
#[cfg(test)]
const WEB_CONTENT_TERMINATION_GATEWAY_FALLBACK_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(50);

/// Retire the current document when the OS destroys `"main"`
/// (for example when iPadOS calls `sceneDidDisconnect:` in background).
pub(crate) fn on_main_window_destroyed<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if let Some(state) = app.try_state::<Arc<AppState>>() {
        state.reset_main_document(None, false);
    }
}

/// Rebuild `"main"` when iOS reconnects a previously discarded `UIWindowScene`
/// (`RunEvent::SceneRequested` or foreground activation after
/// `sceneDidDisconnect:`). Always opens on `boot_page_url` (Computers or the
/// native reconnecting page) and ensures foreground recovery is running so the
/// app never wakes to an empty black scene. Returns true only for a fresh
/// WebView, whose initial load must precede any liveness probe.
pub fn ensure_main_window_for_scene(app: &tauri::AppHandle) -> bool {
    if app.get_webview_window("main").is_some() {
        return false;
    }
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        tracing::warn!("scene reconnect requested before AppState was managed");
        return false;
    };
    let state = Arc::clone(state.inner());
    let url = match boot::boot_page_url(&state) {
        Ok(url) => url,
        Err(error) => {
            tracing::warn!(%error, "computing boot URL for reconnected scene failed");
            computers_unavailable_url()
        }
    };
    let (build_url, native_page) = boot::main_build_target(&url);
    let builder =
        tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::External(build_url))
            .title("Chan")
            .initialization_script(boot::MOBILE_KEY_BRIDGE_JS);
    let builder = {
        let app_for_navigation = app.clone();
        let state_for_navigation = Arc::clone(&state);
        let gate = navigation::ExternalOpenGate::default();
        builder.on_navigation(move |url| {
            navigation::filter_main(&app_for_navigation, &state_for_navigation, &gate, url)
        })
    };
    #[cfg(target_os = "ios")]
    let builder = builder.with_input_accessory_view_builder(|_| None);
    #[cfg(target_os = "ios")]
    let builder = {
        let downloads = downloads::Downloads::new(std::env::temp_dir().join("downloads"));
        builder
            .on_download(move |webview, event| downloads::on_download(&downloads, webview, event))
    };
    let main = match builder.build() {
        Ok(main) => main,
        Err(error) => {
            tracing::error!(%error, "rebuilding main WebView for reconnected scene failed");
            return false;
        }
    };
    if let Some(page) = native_page {
        if let Err(error) = main.navigate(page) {
            tracing::warn!(%error, "navigating rebuilt main WebView to native page failed");
        }
    }
    finish_rebuilt_main_for_scene(app, &state, url);
    true
}

fn finish_rebuilt_main_for_scene<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    url: url::Url,
) {
    let unavailable = url.scheme() == "data";
    state.reset_main_document(Some(url), unavailable);
    if let Ok(platform) = state.platform() {
        platform.on_main_webview_ready();
    }
    tracing::info!(
        unavailable,
        "rebuilt main WebView for reconnected iOS scene"
    );
    if state
        .mobile_suspended
        .load(std::sync::atomic::Ordering::Acquire)
    {
        resume_if_suspended(app);
    } else if unavailable {
        mobile_auth::schedule_listener_recovery(app);
    }
}

// Reserve before spawning so even cancellation before the first poll
// releases the ticket. A newer suspension can supersede a running task.
struct ForegroundResume {
    state: Arc<AppState>,
    epoch: u64,
}

impl ForegroundResume {
    fn reserve(state: &Arc<AppState>, epoch: u64) -> Option<Self> {
        let mut active = state.foreground_resume_epoch.lock().unwrap();
        if *active == Some(epoch)
            || epoch & 1 == 0
            || state
                .suspend_epoch
                .load(std::sync::atomic::Ordering::Acquire)
                != epoch
        {
            return None;
        }
        *active = Some(epoch);
        Some(Self {
            state: Arc::clone(state),
            epoch,
        })
    }
}

impl Drop for ForegroundResume {
    fn drop(&mut self) {
        let mut active = self
            .state
            .foreground_resume_epoch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *active == Some(self.epoch) {
            *active = None;
        }
    }
}

/// Start foreground resume if mobile state is still marked suspended (for
/// example after an iPadOS scene reconnect that bypassed
/// `UIApplicationWillEnterForegroundNotification`).
pub fn resume_if_suspended<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return;
    };
    if !state
        .mobile_suspended
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return;
    }
    let ticket = match mobile_auth::foreground_resume_ticket(app) {
        Ok(ticket) => ticket,
        Err(error) => {
            tracing::warn!(%error, "capturing foreground resume on activation failed");
            return;
        }
    };
    let Some(reservation) = ForegroundResume::reserve(state.inner(), ticket.suspend_epoch) else {
        return;
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let _reservation = reservation;
        let _ = mobile_auth::complete_mobile_foreground_resume(&app, ticket).await;
    });
}

/// Report a silent `WKWebView` WebContent death detected by the iOS platform
/// liveness probe (for example `[wkWebView URL] == nil` or
/// `WKErrorWebContentProcessTerminated` on foreground activation).
pub fn report_main_web_content_terminated<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    expected_gen: u64,
) {
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return;
    };
    record_web_content_termination(app, state.inner(), Some(expected_gen));
}

/// The document an iOS foreground probe can check, excluding cold boot and
/// in-flight navigation. A late JavaScript result belongs only to this generation.
pub fn main_web_content_probe_generation<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Option<u64> {
    let state = app.try_state::<Arc<AppState>>()?;
    let nav = state
        .navigation_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    (nav.committed.url.is_some() && nav.pending.is_none()).then_some(nav.committed.committed_gen)
}

/// Handle `WKWebView`'s `webViewWebContentProcessDidTerminate:` callback on
/// `"main"`. Tauri's default handler would call `webview.reload()` immediately
/// even while `suspend_mobile` still has WireGuard and the CONNECT proxy shut
/// down, leaving `"main"` on a blank black failed provisional load. Record the
/// terminated generation and reload only once listeners and (for gateway pages)
/// WireGuard recovery are ready.
#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
pub(crate) fn on_main_web_content_process_terminated<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
) {
    if webview.label() != "main" {
        return;
    }
    let Some(state) = webview.try_state::<Arc<AppState>>() else {
        return;
    };
    on_main_web_content_process_terminated_for_app(webview.app_handle(), state.inner());
}

pub(crate) fn on_main_web_content_process_terminated_for_app<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
) -> bool {
    record_web_content_termination(app, state, None)
}

fn record_web_content_termination<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    probe_gen: Option<u64>,
) -> bool {
    let dead_gen = {
        let nav = state
            .navigation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dead_gen = nav.committed.committed_gen;
        if probe_gen.is_some_and(|expected| expected != dead_gen || nav.pending.is_some()) {
            return false;
        }
        let mut term = state
            .web_content_termination
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        term.pending_gen = Some(dead_gen);
        dead_gen
    };
    let suspended = state
        .mobile_suspended
        .load(std::sync::atomic::Ordering::SeqCst);
    let proved = state.webview_transport_ready();
    if suspended || !proved {
        if !suspended {
            // The last listener check may have spared a remote editor
            // before WebKit reported that its process was gone.
            mobile_auth::schedule_listener_recovery(app);
        }
        tracing::warn!(
            committed_gen = dead_gen,
            suspended,
            listeners_proved = proved,
            "main WebContent process terminated before transport ready; deferring reload"
        );
        return false;
    }
    if defer_for_gateway_recovery(app, state, dead_gen) {
        return false;
    }
    tracing::warn!(
        committed_gen = dead_gen,
        "main WebContent process terminated in foreground; scheduling reload"
    );
    let app = app.clone();
    let state = Arc::clone(state);
    tauri::async_runtime::spawn(async move {
        let _ = reload_terminated_main_inner(&app, &state, dead_gen).await;
    });
    true
}

/// Reload `"main"` if its WebContent process died while waiting for `gateway_id`
/// to finish foreground WireGuard recovery.
pub(crate) async fn reload_terminated_main_for_gateway<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    gateway_id: &str,
) -> bool {
    let pending = state
        .web_content_termination
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pending_gen;
    let Some(dead_gen) = pending else {
        return false;
    };
    if mobile_auth::committed_gateway_id_for_main(app, state).as_deref() != Some(gateway_id) {
        return false;
    }
    reload_terminated_main_inner(app, state, dead_gen).await
}

// The termination callback can arrive on either side of the resume hook.
// Bind the timeout to the document and foreground run that started it.
fn defer_for_gateway_recovery<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    dead_gen: u64,
) -> bool {
    let Some(id) = mobile_auth::committed_gateway_id_for_main(app, state) else {
        return false;
    };
    if !mobile_auth::is_gateway_recovery_in_flight(state, &id) {
        return false;
    }
    let epoch = state
        .suspend_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    let app = app.clone();
    let state = Arc::clone(state);
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(WEB_CONTENT_TERMINATION_GATEWAY_FALLBACK_TIMEOUT).await;
        if state
            .suspend_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            == epoch
            && state.has_pending_web_content_termination()
            && state.committed_gen() == dead_gen
        {
            navigate_terminated_main(&app, &state, dead_gen, TerminationTarget::Computers).await;
        }
    });
    true
}

pub(crate) async fn reload_terminated_main_after_resume<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
) -> bool {
    let pending = state
        .web_content_termination
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pending_gen;
    let Some(dead_gen) = pending else {
        return false;
    };
    if defer_for_gateway_recovery(app, state, dead_gen) {
        return false;
    }
    reload_terminated_main_inner(app, state, dead_gen).await
}

pub(crate) async fn fallback_terminated_main_to_computers<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    gateway_id: &str,
) -> bool {
    let dead_gen = state.committed_gen();
    if !state.has_pending_web_content_termination()
        || mobile_auth::committed_gateway_id_for_main(app, state).as_deref() != Some(gateway_id)
    {
        return false;
    }
    navigate_terminated_main(app, state, dead_gen, TerminationTarget::Computers).await
}

async fn reload_terminated_main_inner<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    dead_gen: u64,
) -> bool {
    if !state.webview_transport_ready() {
        return false;
    }
    navigate_terminated_main(app, state, dead_gen, TerminationTarget::Reload).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TerminationTarget {
    Reload,
    Computers,
}

async fn navigate_terminated_main<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    dead_gen: u64,
    destination: TerminationTarget,
) -> bool {
    let ticket = state.capture_navigation_ticket();
    if ticket.page_generation != dead_gen {
        let mut term = state
            .web_content_termination
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if term.pending_gen == Some(dead_gen) {
            term.pending_gen = None;
        }
        return false;
    }
    let Some(main) = app.get_webview_window("main") else {
        return false;
    };
    let state = Arc::clone(state);
    let navigate = move || {
        if state
            .mobile_suspended
            .load(std::sync::atomic::Ordering::SeqCst)
            || !state.navigation_ticket_matches(ticket)
        {
            return false;
        }
        // A listener or cache proof can expire while this turn is queued.
        // Keep termination pending until the UI can choose the actual target.
        let current = state.committed_url();
        // Cache cleanup owns the first navigation off the starting page.
        // Listener recovery can also have dispatched the launcher already.
        if current
            .as_ref()
            .is_some_and(|url| *url == webview_cache::starting_url())
            || (state.is_computers_error_page() && state.has_pending_navigation())
        {
            return false;
        }
        let launcher = current
            .as_ref()
            .is_some_and(|url| is_loopback_launcher_page(&state, url));
        let remote = current.filter(|url| {
            destination == TerminationTarget::Reload
                && !launcher
                && state.webview_transport_ready()
                && navigation::http_origin(url)
                    .is_some_and(|origin| state.devservers.entry_for_origin(&origin).is_some())
        });
        let reloading = destination == TerminationTarget::Reload && (launcher || remote.is_some());
        let (target, meta) = if let Some(url) = remote {
            let meta = staged_meta_for_remote_reload(&state, &url, None);
            (url, meta)
        } else if boot::launcher_ready(&state) {
            let Ok(home) = mobile_auth::mobile_launcher_url(&state) else {
                return false;
            };
            (home, state::StagedNavigationMeta::default())
        } else {
            (
                computers_unavailable_url(),
                state::StagedNavigationMeta {
                    target_computers_error_page: true,
                    ..Default::default()
                },
            )
        };
        let unavailable = meta.target_computers_error_page;
        {
            let mut term = state
                .web_content_termination
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if term.pending_gen != Some(dead_gen) {
                return false;
            }
            term.pending_gen = None;
            if reloading
                && !unavailable
                && term
                    .last_reload_at
                    .is_some_and(|at| at.elapsed() < WEB_CONTENT_TERMINATION_RELOAD_COOLDOWN)
            {
                tracing::warn!(
                    committed_gen = dead_gen,
                    "suppressing repeated WebContent termination reload within cooldown"
                );
                return false;
            }
        }
        let app = main.app_handle();
        match navigate_main_on_ui_thread(
            app,
            &main,
            &state,
            target,
            state::NavigationClaim::Exact(ticket),
            meta,
        ) {
            Ok(_) => {
                if unavailable {
                    mobile_auth::schedule_listener_recovery(app);
                } else if reloading {
                    state
                        .web_content_termination
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .last_reload_at = Some(std::time::Instant::now());
                }
                true
            }
            Err(error) => {
                tracing::warn!(committed_gen = dead_gen, %error, "recovering main after WebContent termination failed");
                if !error.contains("superseded") && state.committed_gen() == dead_gen {
                    let mut term = state
                        .web_content_termination
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    term.pending_gen.get_or_insert(dead_gen);
                }
                false
            }
        }
    };
    dispatch_on_main_thread_cancellable(app, None, navigate)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "scheduling WebContent recovery failed");
            false
        })
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct NativeVocabulary {
    pub(crate) version: String,
    pub(crate) build: String,
    pub(crate) commands: Vec<String>,
}

pub(crate) fn native_vocabulary_for<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> NativeVocabulary {
    NativeVocabulary {
        version: app.package_info().version.to_string(),
        build: crate::platform::global()
            .map(|platform| platform.build_id())
            .unwrap_or(CHAN_IOS_BUILD_ID)
            .to_string(),
        commands: runtime_capability::GATEWAY_WINDOW_COMMANDS
            .iter()
            .map(|cmd| (*cmd).to_string())
            .collect(),
    }
}

#[tauri::command]
async fn native_vocabulary(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    first_paint_ms: Option<u32>,
    preflight_protocol: Option<u32>,
) -> NativeVocabulary {
    if window.label() == "main" {
        if let Some(state) = app.try_state::<Arc<AppState>>() {
            close_preflight::record_native_vocabulary(state.inner(), preflight_protocol);
        }
    }
    #[cfg(feature = "diagnostic-log")]
    if let Some(navigation_ms) = first_paint_ms {
        if window.label() == "main"
            && app.try_state::<Arc<AppState>>().is_some_and(|state| {
                window
                    .url()
                    .is_ok_and(|url| is_loopback_launcher_page(state.inner(), &url))
            })
        {
            tracing::info!(
                target: "chan_mobile::timing",
                stage = "launcher.first_paint",
                navigation_ms,
                thread = ?std::thread::current().id(),
                "mobile timing"
            );
        }
    }
    #[cfg(not(feature = "diagnostic-log"))]
    let _ = first_paint_ms;
    native_vocabulary_for(&app)
}

#[tauri::command]
async fn open_external_url(app: tauri::AppHandle, url: String) -> Result<(), String> {
    external_open::open(&app, &url)
}

async fn devserver_workspace_path(
    conn: &devserver::DevserverConn,
    workspace_id: Option<String>,
) -> Result<String, String> {
    let workspace_id =
        workspace_id.ok_or_else(|| "a workspace window needs a workspace id".to_string())?;
    let wanted = workspace_id.trim_start_matches('/');
    devserver::fetch_workspaces(conn)
        .await?
        .into_iter()
        .find(|row| row.prefix.trim_start_matches('/') == wanted)
        .map(|row| row.path)
        .ok_or_else(|| format!("no workspace {wanted} on this devserver"))
}

fn is_loopback_launcher_page(state: &AppState, current: &url::Url) -> bool {
    mobile_auth::mobile_launcher_url(state).is_ok_and(|home| same_page(current, &home))
}

fn resolve_devserver_id_for_window(state: &AppState, current: &url::Url) -> Option<String> {
    if is_loopback_launcher_page(state, current) {
        return None;
    }
    let exact_origin = current.origin().ascii_serialization();
    if let Some((id, _)) = state.devservers.entry_for_origin(&exact_origin) {
        return Some(id);
    }
    if let Some(lib_id) = current
        .query_pairs()
        .find(|(k, _)| k == "lib")
        .map(|(_, v)| v.into_owned())
        .filter(|lib| lib.starts_with("lib-"))
    {
        if let Some(id) = state.devserver_feed.devserver_id_for_library(&lib_id) {
            return Some(id);
        }
    }
    state
        .last_remote_origin_snapshot()
        .and_then(|(origin, id)| (origin == exact_origin).then_some(id))
}

fn is_remote_devserver_page(state: &AppState, current: &url::Url) -> bool {
    if is_loopback_launcher_page(state, current) {
        return false;
    }
    let exact_origin = current.origin().ascii_serialization();
    state.devservers.entry_for_origin(&exact_origin).is_some()
        || current
            .query_pairs()
            .any(|(k, v)| k == "lib" && v.starts_with("lib-"))
        || state
            .last_remote_origin_snapshot()
            .is_some_and(|(origin, _)| origin == exact_origin)
}

pub(crate) async fn focus_library_window_impl<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    window: &tauri::WebviewWindow<R>,
    window_id: String,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    if window_id.is_empty() || window_id.contains("::") {
        return Err(format!("invalid window id {window_id:?}"));
    }
    let (committed_url, ticket) = state.capture_committed_url_and_ticket();
    let current = match committed_url {
        Some(url) => url,
        None => window
            .url()
            .map_err(|e| format!("reading window URL: {e}"))?,
    };
    let exact_origin = current.origin().ascii_serialization();
    let (id, conn) = state
        .devservers
        .entry_for_origin(&exact_origin)
        .ok_or_else(|| "window does not belong to a connected devserver".to_string())?;
    let record = match state.devserver_feed.record_for_window_id(&window_id) {
        Some((owner_id, record)) if owner_id == id => record,
        _ => devserver::fetch_library_windows(&id, &conn)
            .await?
            .into_iter()
            .find(|r| r.window_id == window_id)
            .ok_or_else(|| format!("window {window_id} was not found"))?,
    };
    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }
    let already_open = current
        .query_pairs()
        .any(|(k, v)| k == "w" && v == window_id);
    if already_open {
        if record.hidden {
            devserver::set_window_visibility(&conn, &record.window_id, false).await?;
            if let Err(error) = refresh_devserver_windows(state, &id, &conn).await {
                tracing::warn!(devserver = %id, %error, "refreshing devserver windows after focus unhide failed");
            }
        }
        return Ok(close_preflight::MobileLeaveOutcome::stayed("already_open"));
    }
    let approved = match close_preflight::run_mobile_leave_preflight(
        state,
        window,
        ticket.page_generation,
        close_preflight::ClosePreflightAction::SwitchWindow,
        close_preflight::NORMAL_DRAIN_MS,
        close_preflight::ActiveTransferKind::None,
        true,
    )
    .await
    {
        close_preflight::MobilePreflightDecision::Cancel { reason } => {
            return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
        }
        close_preflight::MobilePreflightDecision::Bypass { .. }
        | close_preflight::MobilePreflightDecision::ProceedUnverified => None,
        close_preflight::MobilePreflightDecision::Proceed(approved) => Some(approved),
    };
    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }
    let prepared_nav =
        mobile_auth::prepare_open_existing_window(app, state, &id, &record, None).await?;
    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }
    let prepared_commit = if let Some(approved) = approved {
        match close_preflight::run_mobile_commit_prepare(
            state,
            window,
            approved,
            close_preflight::ActiveTransferKind::None,
        )
        .await
        {
            close_preflight::MobileCommitPrepareOutcome::Ready(prepared) => Some(prepared),
            close_preflight::MobileCommitPrepareOutcome::Aborted { reason } => {
                return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
            }
        }
    } else {
        None
    };
    match mobile_auth::commit_prepared_remote_nav(
        app,
        state,
        window.clone(),
        prepared_nav,
        state::NavigationClaim::Exact(ticket),
        None,
        prepared_commit,
    )
    .await
    {
        Ok(()) => Ok(close_preflight::MobileLeaveOutcome::Navigated),
        Err(error) if error.contains("superseded") || error.contains("commit gate refused") => {
            Ok(close_preflight::MobileLeaveOutcome::stayed(error))
        }
        Err(error) => Err(error),
    }
}

#[tauri::command]
async fn focus_library_window(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    window: tauri::WebviewWindow,
    window_id: String,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    focus_library_window_impl(&app, state.inner(), &window, window_id).await
}

pub(crate) async fn create_library_window_impl<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    window: &tauri::WebviewWindow<R>,
    kind: chan_server::WindowKind,
    workspace_id: Option<String>,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    let (committed_url, ticket) = state.capture_committed_url_and_ticket();
    let current = match committed_url {
        Some(url) => url,
        None => window
            .url()
            .map_err(|e| format!("reading window URL: {e}"))?,
    };
    let exact_origin = current.origin().ascii_serialization();
    let (id, conn) = state
        .devservers
        .entry_for_origin(&exact_origin)
        .ok_or_else(|| "window does not belong to a connected devserver".to_string())?;
    let workspace_path = match kind {
        chan_server::WindowKind::Terminal => None,
        chan_server::WindowKind::Workspace => {
            Some(devserver_workspace_path(&conn, workspace_id).await?)
        }
    };
    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }
    let approved = match close_preflight::run_mobile_leave_preflight(
        state,
        window,
        ticket.page_generation,
        close_preflight::ClosePreflightAction::SwitchWindow,
        close_preflight::NORMAL_DRAIN_MS,
        close_preflight::ActiveTransferKind::None,
        true,
    )
    .await
    {
        close_preflight::MobilePreflightDecision::Cancel { reason } => {
            return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
        }
        close_preflight::MobilePreflightDecision::Bypass { .. }
        | close_preflight::MobilePreflightDecision::ProceedUnverified => None,
        close_preflight::MobilePreflightDecision::Proceed(approved) => Some(approved),
    };
    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }
    let prepared_nav =
        mobile_auth::prepare_open_devserver(app, state, &id, kind, workspace_path, false).await?;
    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }
    let prepared_commit = if let Some(approved) = approved {
        match close_preflight::run_mobile_commit_prepare(
            state,
            window,
            approved,
            close_preflight::ActiveTransferKind::None,
        )
        .await
        {
            close_preflight::MobileCommitPrepareOutcome::Ready(prepared) => Some(prepared),
            close_preflight::MobileCommitPrepareOutcome::Aborted { reason } => {
                return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
            }
        }
    } else {
        None
    };
    match mobile_auth::commit_prepared_remote_nav(
        app,
        state,
        window.clone(),
        prepared_nav,
        state::NavigationClaim::Exact(ticket),
        None,
        prepared_commit,
    )
    .await
    {
        Ok(()) => Ok(close_preflight::MobileLeaveOutcome::Navigated),
        Err(error) if error.contains("superseded") || error.contains("commit gate refused") => {
            Ok(close_preflight::MobileLeaveOutcome::stayed(error))
        }
        Err(error) => Err(error),
    }
}

#[tauri::command]
async fn create_library_window(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    window: tauri::WebviewWindow,
    kind: chan_server::WindowKind,
    workspace_id: Option<String>,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    create_library_window_impl(&app, state.inner(), &window, kind, workspace_id).await
}

pub(crate) async fn open_new_window_impl<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    window: &tauri::WebviewWindow<R>,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    let (committed_url, ticket) = state.capture_committed_url_and_ticket();
    let current = match committed_url {
        Some(url) => url,
        None => window
            .url()
            .map_err(|e| format!("reading window URL: {e}"))?,
    };
    let exact_origin = current.origin().ascii_serialization();
    let (id, conn) = state
        .devservers
        .entry_for_origin(&exact_origin)
        .ok_or_else(|| "window does not belong to a connected devserver".to_string())?;
    let active_window_id = current
        .query_pairs()
        .find(|(k, _)| k == "w")
        .map(|(_, v)| v.into_owned());
    let record = if let Some(wid) = active_window_id.as_deref() {
        match state.devserver_feed.record_for_window_id(wid) {
            Some((owner_id, record)) if owner_id == id => Some(record),
            _ => devserver::fetch_library_windows(&id, &conn)
                .await
                .ok()
                .and_then(|windows| windows.into_iter().find(|r| r.window_id == wid)),
        }
    } else {
        None
    };
    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }
    if let Some(r) = &record {
        if r.tmux.as_ref().is_some_and(|mark| !mark.control) {
            let state_for_ui = Arc::clone(state);
            let window_for_ui = window.clone();
            return match dispatch_on_main_thread_cancellable(app, None, move || {
                if !state_for_ui.navigation_ticket_matches(ticket) {
                    return Ok(close_preflight::MobileLeaveOutcome::stayed(
                        "navigation_changed",
                    ));
                }
                window_for_ui
                    .eval(TMUX_NEW_WINDOW_DISPATCH_JS)
                    .map_err(|e| format!("asking the tmux window for a new window: {e}"))?;
                Ok(close_preflight::MobileLeaveOutcome::stayed(
                    "tmux_new_window",
                ))
            })
            .await
            {
                Ok(result) => result,
                Err(error) => Err(error.to_string()),
            };
        }
    }
    let (kind, workspace_path) = match record {
        Some(r) => {
            let workspace_path = match r.kind {
                chan_server::WindowKind::Terminal => None,
                chan_server::WindowKind::Workspace => r.workspace_path,
            };
            (r.kind, workspace_path)
        }
        None => (chan_server::WindowKind::Terminal, None),
    };
    let approved = match close_preflight::run_mobile_leave_preflight(
        state,
        window,
        ticket.page_generation,
        close_preflight::ClosePreflightAction::SwitchWindow,
        close_preflight::NORMAL_DRAIN_MS,
        close_preflight::ActiveTransferKind::None,
        true,
    )
    .await
    {
        close_preflight::MobilePreflightDecision::Cancel { reason } => {
            return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
        }
        close_preflight::MobilePreflightDecision::Bypass { .. }
        | close_preflight::MobilePreflightDecision::ProceedUnverified => None,
        close_preflight::MobilePreflightDecision::Proceed(approved) => Some(approved),
    };
    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }
    let prepared_nav =
        mobile_auth::prepare_open_devserver(app, state, &id, kind, workspace_path, false).await?;
    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }
    let prepared_commit = if let Some(approved) = approved {
        match close_preflight::run_mobile_commit_prepare(
            state,
            window,
            approved,
            close_preflight::ActiveTransferKind::None,
        )
        .await
        {
            close_preflight::MobileCommitPrepareOutcome::Ready(prepared) => Some(prepared),
            close_preflight::MobileCommitPrepareOutcome::Aborted { reason } => {
                return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
            }
        }
    } else {
        None
    };
    match mobile_auth::commit_prepared_remote_nav(
        app,
        state,
        window.clone(),
        prepared_nav,
        state::NavigationClaim::Exact(ticket),
        None,
        prepared_commit,
    )
    .await
    {
        Ok(()) => Ok(close_preflight::MobileLeaveOutcome::Navigated),
        Err(error) if error.contains("superseded") || error.contains("commit gate refused") => {
            Ok(close_preflight::MobileLeaveOutcome::stayed(error))
        }
        Err(error) => Err(error),
    }
}

#[tauri::command]
async fn open_new_window(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    window: tauri::WebviewWindow,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    open_new_window_impl(&app, state.inner(), &window).await
}

pub(crate) async fn toggle_launcher_panel_impl<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &Arc<AppState>,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    let home = mobile_auth::mobile_launcher_url(state)?;
    let (committed_url, ticket) = state.capture_committed_url_and_ticket();
    let current = committed_url.or_else(|| window.url().ok());
    if current.as_ref().is_some_and(|url| same_page(url, &home)) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "already_on_launcher",
        ));
    }
    let approved = match close_preflight::run_mobile_leave_preflight(
        state,
        window,
        ticket.page_generation,
        close_preflight::ClosePreflightAction::SwitchComputers,
        close_preflight::NORMAL_DRAIN_MS,
        close_preflight::ActiveTransferKind::None,
        true,
    )
    .await
    {
        close_preflight::MobilePreflightDecision::Cancel { reason } => {
            return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
        }
        close_preflight::MobilePreflightDecision::Bypass { .. }
        | close_preflight::MobilePreflightDecision::ProceedUnverified => None,
        close_preflight::MobilePreflightDecision::Proceed(approved) => Some(approved),
    };
    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }
    if mobile_auth::ensure_computers_listener_for_leave(window.app_handle(), state)
        .await
        .is_err()
    {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "launcher_unavailable",
        ));
    }
    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }
    let prepared = if let Some(approved) = approved {
        match close_preflight::run_mobile_commit_prepare(
            state,
            window,
            approved,
            close_preflight::ActiveTransferKind::None,
        )
        .await
        {
            close_preflight::MobileCommitPrepareOutcome::Ready(prepared) => Some(prepared),
            close_preflight::MobileCommitPrepareOutcome::Aborted { reason } => {
                return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
            }
        }
    } else {
        None
    };
    match mobile_auth::navigate_main_to_launcher_with_prepared_async(
        window.app_handle(),
        window,
        state,
        state::NavigationClaim::Exact(ticket),
        prepared,
        None,
        None,
    )
    .await
    {
        Ok(_) => Ok(close_preflight::MobileLeaveOutcome::Navigated),
        Err(error) if error.contains("superseded") || error.contains("commit gate refused") => {
            Ok(close_preflight::MobileLeaveOutcome::stayed(error))
        }
        Err(error) => Err(error),
    }
}

#[tauri::command]
async fn toggle_launcher_panel(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    toggle_launcher_panel_impl(&window, state.inner()).await
}

#[tauri::command]
fn close_window_refusal() -> Option<String> {
    None
}

struct PendingRemoteDiscard {
    devserver_id: String,
    window_id: String,
    exact_origin: String,
}

pub(crate) async fn request_close_window_impl<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &Arc<AppState>,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    // Atomically capture `(committed_url, ticket)` without bumping epoch and
    // snapshot the candidate remote discard without issuing DELETE during
    // unfrozen prep.
    let (current, ticket) = {
        #[cfg(feature = "diagnostic-log")]
        let _timing = timing::Span::new("close.webview_url");
        let (committed_url, ticket) = state.capture_committed_url_and_ticket();
        let current = committed_url
            .or_else(|| window.url().ok())
            .ok_or_else(|| "reading window URL: unavailable".to_string())?;
        (current, ticket)
    };
    if is_loopback_launcher_page(state, &current) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "already_on_launcher",
        ));
    }
    let window_id = current
        .query_pairs()
        .find(|(k, _)| k == "w")
        .map(|(_, v)| v.into_owned())
        .filter(|id| !id.is_empty());
    let exact_origin = current.origin().ascii_serialization();
    let pending_discard = window_id.as_deref().and_then(|wid| {
        let (devserver_id, _conn) = state.devservers.entry_for_origin(&exact_origin)?;
        let owned = state
            .devserver_feed
            .record_for_window_id(wid)
            .is_some_and(|(owner, _)| owner == devserver_id);
        owned.then(|| PendingRemoteDiscard {
            devserver_id,
            window_id: wid.to_string(),
            exact_origin: exact_origin.clone(),
        })
    });

    let approved = match close_preflight::run_mobile_leave_preflight(
        state,
        window,
        ticket.page_generation,
        close_preflight::ClosePreflightAction::Close,
        close_preflight::NORMAL_DRAIN_MS,
        close_preflight::ActiveTransferKind::None,
        true,
    )
    .await
    {
        close_preflight::MobilePreflightDecision::Cancel { reason } => {
            return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
        }
        close_preflight::MobilePreflightDecision::Bypass { .. }
        | close_preflight::MobilePreflightDecision::ProceedUnverified => None,
        close_preflight::MobilePreflightDecision::Proceed(approved) => Some(approved),
    };

    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }

    if mobile_auth::ensure_computers_listener_for_leave(window.app_handle(), state)
        .await
        .is_err()
    {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "launcher_unavailable",
        ));
    }

    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }

    let prepared_commit = if let Some(approved) = approved {
        match close_preflight::run_mobile_commit_prepare(
            state,
            window,
            approved,
            close_preflight::ActiveTransferKind::None,
        )
        .await
        {
            close_preflight::MobileCommitPrepareOutcome::Ready(prepared) => Some(prepared),
            close_preflight::MobileCommitPrepareOutcome::Aborted { reason } => {
                return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
            }
        }
    } else {
        None
    };

    let operation_id = prepared_commit
        .as_ref()
        .map(|p| p.operation_id.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let close_guard = close_preflight::ActiveCloseWindowGuard::install(
        Arc::clone(state),
        close_preflight::ActiveCloseWindow {
            operation_id,
            committed_gen: ticket.page_generation,
            devserver_id: pending_discard
                .as_ref()
                .map(|d| d.devserver_id.clone())
                .unwrap_or_default(),
            window_id: window_id.clone(),
            dispatch_id: None,
        },
    );
    let (departure_tx, departure_rx) = tokio::sync::oneshot::channel();
    let dispatch_id = match mobile_auth::navigate_main_to_launcher_with_prepared_async(
        window.app_handle(),
        window,
        state,
        state::NavigationClaim::Exact(ticket),
        prepared_commit,
        None,
        Some(departure_tx),
    )
    .await
    {
        Ok(dispatch_id) => dispatch_id,
        Err(error) => {
            drop(close_guard);
            if error.contains("superseded") || error.contains("commit gate refused") {
                return Ok(close_preflight::MobileLeaveOutcome::stayed(error));
            }
            return Err(error);
        }
    };
    close_guard.set_dispatch_id(dispatch_id);

    // `navigate_main_on_ui_thread` is the sole owner of the uncommitted
    // departure bound timer; await its departure proof directly.
    match departure_rx.await {
        Ok(true) => {}
        Ok(false) | Err(_) => {
            if state.close_preflight.take_dispatch_timed_out(dispatch_id) {
                tracing::warn!(
                    dispatch_id,
                    "request_close_window departure timed out; aborting remote discard"
                );
                if let Some(ref discard) = pending_discard {
                    let display_name = state
                        .devservers
                        .get(&discard.devserver_id)
                        .map(|c| c.name)
                        .unwrap_or_else(|| discard.devserver_id.clone());
                    notify_launcher(
                        window.app_handle(),
                        state,
                        gateway::LauncherNotice::new(
                            "error",
                            "devserver",
                            &discard.devserver_id,
                            &display_name,
                            "Closing window failed",
                            "Timed out waiting to leave the window before discarding it.",
                        ),
                    );
                }
                drop(close_guard);
                return Ok(close_preflight::MobileLeaveOutcome::stayed(
                    "departure_timeout",
                ));
            }
            drop(close_guard);
            return Ok(close_preflight::MobileLeaveOutcome::stayed(
                "departure_failed",
            ));
        }
    }

    // Single-owner post-departure DELETE using the current connection only if
    // exact_origin is still owned by the same devserver_id.
    if let Some(discard) = pending_discard {
        if let Some((current_owner, conn)) =
            state.devservers.entry_for_origin(&discard.exact_origin)
        {
            if current_owner == discard.devserver_id {
                let discarded = {
                    #[cfg(feature = "diagnostic-log")]
                    let _timing = timing::Span::new("close.remote_discard");
                    devserver::discard_library_window(&conn, &discard.window_id).await
                };
                match discarded {
                    Ok(()) => {
                        let refreshed = {
                            #[cfg(feature = "diagnostic-log")]
                            let _timing = timing::Span::new("close.remote_refresh");
                            refresh_devserver_windows(state, &discard.devserver_id, &conn).await
                        };
                        if let Err(error) = refreshed {
                            tracing::warn!(
                                devserver = %discard.devserver_id,
                                %error,
                                "refreshing devserver windows after close failed"
                            );
                        }
                        refresh_launcher(window.app_handle(), state);
                    }
                    Err(error) => {
                        tracing::warn!(
                            devserver = %discard.devserver_id,
                            window = %discard.window_id,
                            %error,
                            "discarding remote window on close failed"
                        );
                        notify_launcher(
                            window.app_handle(),
                            state,
                            gateway::LauncherNotice::new(
                                "error",
                                "devserver",
                                &discard.devserver_id,
                                &conn.name,
                                "Closing window failed",
                                &error,
                            ),
                        );
                    }
                }
            }
        }
    }
    drop(close_guard);
    Ok(close_preflight::MobileLeaveOutcome::Navigated)
}

#[tauri::command]
async fn request_close_window(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    #[cfg(feature = "diagnostic-log")]
    let _timing = timing::Span::new("close.ipc");
    request_close_window_impl(&window, state.inner()).await
}

async fn ensure_computers_listener<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
) -> Result<(), String> {
    if let Err(error) = mobile_auth::restart_listeners(window.app_handle(), state).await {
        mobile_auth::schedule_listener_recovery(window.app_handle());
        return Err(error);
    }
    state.cancel_listener_recovery();
    Ok(())
}

pub(crate) fn show_computers_unavailable_on_ui_thread<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
) {
    let meta = state::StagedNavigationMeta {
        target_computers_error_page: true,
        ..Default::default()
    };
    if let Err(error) = navigate_main_on_ui_thread(
        window.app_handle(),
        window,
        state,
        computers_unavailable_url(),
        state::NavigationClaim::Force,
        meta,
    ) {
        tracing::warn!(%error, "native Computers error page navigation failed");
        if let Err(close_error) = window.close() {
            tracing::warn!(%close_error, "closing unsafe mobile webview failed");
        }
    }
}

pub(crate) fn show_computers_unavailable<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
) {
    let app = window.app_handle();
    if let Some(state_arc) = app.try_state::<Arc<AppState>>() {
        let window_for_ui = window.clone();
        let state_for_ui = Arc::clone(state_arc.inner());
        if let Err(error) = app.run_on_main_thread(move || {
            show_computers_unavailable_on_ui_thread(&window_for_ui, &state_for_ui);
        }) {
            tracing::warn!(%error, "scheduling Computers error page on main thread failed");
            show_computers_unavailable_on_ui_thread(window, state);
        }
    } else {
        show_computers_unavailable_on_ui_thread(window, state);
    }
}

pub(crate) fn computers_unavailable_url() -> url::Url {
    // This page has no dependency on either local listener or the remote gateway.
    const PAGE: &str = "data:text/html,%3Chtml%3E%3Cmeta%20name%3Dviewport%20content%3Dwidth%3Ddevice-width%3E%3Cbody%3E%3Ch1%3EComputers%20is%20unavailable%3C%2Fh1%3E%3Cp%3EThe%20app%20is%20reconnecting%20to%20its%20local%20server.%20This%20can%20take%20a%20minute%20or%20more.%3C%2Fp%3E%3C%2Fbody%3E%3C%2Fhtml%3E";
    PAGE.parse().expect("static error page URL")
}

pub(crate) async fn show_computers_for_window_impl<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &Arc<AppState>,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    let (current, entry_ticket) = {
        #[cfg(feature = "diagnostic-log")]
        let _timing = timing::Span::new("show.webview_url");
        let (committed_url, ticket) = state.capture_committed_url_and_ticket();
        let current = match committed_url {
            Some(url) => url,
            None => window
                .url()
                .map_err(|e| format!("reading window URL: {e}"))?,
        };
        (current, ticket)
    };
    if !is_remote_devserver_page(state, &current) {
        return Err("window is not on a devserver page".to_string());
    }
    let card = resolve_devserver_id_for_window(state, &current);
    let approved = match close_preflight::run_mobile_leave_preflight(
        state,
        window,
        entry_ticket.page_generation,
        close_preflight::ClosePreflightAction::SwitchComputers,
        close_preflight::NORMAL_DRAIN_MS,
        close_preflight::ActiveTransferKind::None,
        true,
    )
    .await
    {
        close_preflight::MobilePreflightDecision::Cancel { reason } => {
            return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
        }
        close_preflight::MobilePreflightDecision::Bypass { .. }
        | close_preflight::MobilePreflightDecision::ProceedUnverified => None,
        close_preflight::MobilePreflightDecision::Proceed(approved) => Some(approved),
    };
    let ticket = match state.claim_async_leave_ticket_for(entry_ticket) {
        Ok(ticket) => ticket,
        Err(_) => {
            return Ok(close_preflight::MobileLeaveOutcome::stayed(
                "navigation_changed",
            ));
        }
    };
    let listeners = {
        #[cfg(feature = "diagnostic-log")]
        let _timing = timing::Span::new("show.ensure_listeners");
        mobile_auth::ensure_computers_listener_for_leave(window.app_handle(), state).await
    };
    if listeners.is_err() {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "launcher_unavailable",
        ));
    }
    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }
    let prepared = if let Some(approved) = approved {
        match close_preflight::run_mobile_commit_prepare(
            state,
            window,
            approved,
            close_preflight::ActiveTransferKind::None,
        )
        .await
        {
            close_preflight::MobileCommitPrepareOutcome::Ready(prepared) => Some(prepared),
            close_preflight::MobileCommitPrepareOutcome::Aborted { reason } => {
                return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
            }
        }
    } else {
        None
    };
    match mobile_auth::navigate_main_to_launcher_with_prepared_async(
        window.app_handle(),
        window,
        state,
        state::NavigationClaim::Exact(ticket),
        prepared,
        Some(card),
        None,
    )
    .await
    {
        Ok(_) => Ok(close_preflight::MobileLeaveOutcome::Navigated),
        Err(error) => {
            if error.contains("superseded") || error.contains("commit gate refused") {
                Ok(close_preflight::MobileLeaveOutcome::stayed(error))
            } else {
                Err(error)
            }
        }
    }
}

#[tauri::command]
async fn show_computers_for_window(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    #[cfg(feature = "diagnostic-log")]
    let _timing = timing::Span::new("show.ipc");
    show_computers_for_window_impl(&window, state.inner()).await
}

/// Emit what waited for the launcher on `"main"`: the pending notices, then
/// the pending show-computers card. Runs only on the loopback launcher page,
/// once its listeners attach, and marks that page as listening for later
/// notices. A call from a page `"main"` has since replaced (its generation
/// is not current) does nothing: what waits stays for the next launcher.
pub(crate) fn mobile_deliver_pending_show_card_impl<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
    generation: u64,
) -> Result<(), String> {
    if window.label() != "main" {
        return Err("launcher card delivery is restricted to main".to_string());
    }
    let home = mobile_auth::mobile_launcher_url(state)?;
    let current = window
        .url()
        .map_err(|e| format!("reading window URL: {e}"))?;
    if !same_page(&current, &home) {
        return Err("launcher card delivery requires the loopback launcher page".to_string());
    }
    // Strict lock order: `pending_notices -> navigation_lock`.
    let notices = {
        let mut pending = state
            .pending_notices
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !state.mark_launcher_listening(generation) {
            return Ok(());
        }
        std::mem::take(&mut *pending)
    };
    for notice in &notices {
        gateway::emit_launcher_notice(app, Some(state), notice);
    }
    let Some(card) = state
        .pending_show_card
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    else {
        return Ok(());
    };
    emit_to_launcher(
        app,
        Some(state),
        "launcher-show-devserver-card",
        serde_json::json!({ "devserverId": card }),
    )
    .map_err(|e| format!("emitting launcher-show-devserver-card: {e}"))
}

/// The most launcher notices kept for a launcher that is not listening: as
/// many as the launcher shows at once (`MAX_NOTICES` in its
/// `notices.svelte.ts`).
pub(crate) const PENDING_NOTICES_MAX: usize = 4;

/// Show the person a launcher notice: at once when the launcher page on
/// `"main"` is current and has proven its listener, else once the next
/// launcher page does, since another page, or a launcher still loading or
/// being replaced, has no listener to hear it. A newer pending notice about
/// the same source replaces the older one.
pub(crate) fn notify_launcher<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    notice: gateway::LauncherNotice,
) {
    // Strict lock order: `pending_notices -> navigation_lock`.
    let mut pending = state
        .pending_notices
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if state.launcher_is_listening() {
        drop(pending);
        gateway::emit_launcher_notice(app, Some(state), &notice);
        return;
    }
    pending.retain(|queued| queued.source_id() != notice.source_id());
    pending.push(notice);
    let excess = pending.len().saturating_sub(PENDING_NOTICES_MAX);
    pending.drain(..excess);
}

/// Emit an event only the launcher listens for: its notices, the sign-in
/// result, the serve-set signal, Abandon's and the show-computers card.
/// It goes out only while the page `"main"` shows is a launcher that proved
/// its listener on the current load (by `state`, the app's state; none
/// proves nothing), or while there is no webview at all,
/// so a devserver's page in `"main"` never hears what these payloads name
/// (other rows, the sign-in's label and expiry, error texts). Tauri cannot
/// hold an event back from a page's own listener (a listener on any target
/// hears every emit), so the check is made here, before emitting. An event
/// held back is dropped: the launcher reads current rows and sign-in state
/// when it loads, and a notice that must wait goes through
/// [`notify_launcher`].
pub(crate) fn emit_to_launcher<R: tauri::Runtime, S: serde::Serialize + Clone>(
    app: &tauri::AppHandle<R>,
    state: Option<&AppState>,
    event: &str,
    payload: S,
) -> tauri::Result<()> {
    if !launcher_is_listening(app, state) {
        tracing::debug!(
            event,
            "held back a launcher event from a page that is no launcher"
        );
        return Ok(());
    }
    tauri::Emitter::emit(app, event, payload)
}

fn launcher_is_listening<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: Option<&AppState>,
) -> bool {
    if app.webview_windows().is_empty() {
        return true;
    }
    let Some(state) = state else {
        return false;
    };
    state.launcher_is_listening()
}

#[tauri::command]
fn mobile_deliver_pending_show_card(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<AppState>>,
    generation: u64,
) -> Result<(), String> {
    mobile_deliver_pending_show_card_impl(&app, &window, state.inner(), generation)
}

enum PreparedReconnectTarget {
    Remote {
        prepared: Box<mobile_auth::PreparedRemoteNav>,
        generation: u64,
    },
    Launcher,
    AlreadyOnLauncher,
}

pub(crate) async fn reconnect_devserver_for_window_impl<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    window: &tauri::WebviewWindow<R>,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    let (committed_url, entry_ticket) = state.capture_committed_url_and_ticket();
    let current = match committed_url {
        Some(url) => url,
        None => window
            .url()
            .map_err(|e| format!("reading window URL: {e}"))?,
    };
    let Some(id) = resolve_devserver_id_for_window(state, &current) else {
        return Err("the active devserver could not be identified".into());
    };
    if state
        .devserver_connecting
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&id)
    {
        return Err("the devserver is already reconnecting".into());
    }
    let approved = match close_preflight::run_mobile_leave_preflight(
        state,
        window,
        entry_ticket.page_generation,
        close_preflight::ClosePreflightAction::Disconnect,
        close_preflight::NORMAL_DRAIN_MS,
        close_preflight::ActiveTransferKind::None,
        true,
    )
    .await
    {
        close_preflight::MobilePreflightDecision::Cancel { reason } => {
            return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
        }
        close_preflight::MobilePreflightDecision::Bypass { .. }
        | close_preflight::MobilePreflightDecision::ProceedUnverified => None,
        close_preflight::MobilePreflightDecision::Proceed(approved) => Some(approved),
    };

    let generation = state.native_policy_generation(&id);
    if !state.navigation_ticket_matches(entry_ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }
    let ticket = entry_ticket;
    let current_window_id = current
        .query_pairs()
        .find(|(k, _)| k == "w")
        .map(|(_, v)| v.into_owned());

    let bound = std::time::Duration::from_secs(30);
    #[cfg(test)]
    let bound = state
        .reconnect_timeout_for_test
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .unwrap_or(bound);
    let target = match tokio::time::timeout(
        bound,
        reconnect_devserver_prep(
            app,
            state,
            window,
            &id,
            generation,
            ticket,
            current_window_id,
        ),
    )
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            state.cancel_devserver(&id);
            return Err("restarting the devserver timed out after 30 seconds".into());
        }
    };

    if matches!(target, PreparedReconnectTarget::AlreadyOnLauncher) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "already_on_launcher",
        ));
    }

    if !state.navigation_ticket_matches(ticket) {
        return Err("a newer navigation superseded the reconnect".into());
    }
    if let PreparedReconnectTarget::Launcher = &target {
        if mobile_auth::ensure_computers_listener_for_leave(app, state)
            .await
            .is_err()
        {
            return Ok(close_preflight::MobileLeaveOutcome::stayed(
                "launcher_unavailable",
            ));
        }
    }
    if !state.navigation_ticket_matches(ticket) {
        return Err("a newer navigation superseded the reconnect".into());
    }

    let prepared_commit = if let Some(approved) = approved {
        match close_preflight::run_mobile_commit_prepare(
            state,
            window,
            approved,
            close_preflight::ActiveTransferKind::None,
        )
        .await
        {
            close_preflight::MobileCommitPrepareOutcome::Ready(prepared) => Some(prepared),
            close_preflight::MobileCommitPrepareOutcome::Aborted { reason } => {
                return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
            }
        }
    } else {
        None
    };

    match target {
        PreparedReconnectTarget::Remote {
            prepared,
            generation,
        } => {
            match mobile_auth::commit_prepared_remote_nav(
                app,
                state,
                window.clone(),
                *prepared,
                state::NavigationClaim::Exact(ticket),
                Some((generation, ticket.navigation_epoch)),
                prepared_commit,
            )
            .await
            {
                Ok(()) => Ok(close_preflight::MobileLeaveOutcome::Navigated),
                Err(error) if error.contains("commit gate refused") => {
                    Ok(close_preflight::MobileLeaveOutcome::stayed(error))
                }
                Err(error) => Err(error),
            }
        }
        PreparedReconnectTarget::Launcher => {
            match mobile_auth::navigate_main_to_launcher_with_prepared_async(
                app,
                window,
                state,
                state::NavigationClaim::Exact(ticket),
                prepared_commit,
                None,
                None,
            )
            .await
            {
                Ok(_) => Ok(close_preflight::MobileLeaveOutcome::Navigated),
                Err(error) if error.contains("commit gate refused") => {
                    Ok(close_preflight::MobileLeaveOutcome::stayed(error))
                }
                Err(error) => Err(error),
            }
        }
        PreparedReconnectTarget::AlreadyOnLauncher => Ok(
            close_preflight::MobileLeaveOutcome::stayed("already_on_launcher"),
        ),
    }
}

async fn reconnect_devserver_prep<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    window: &tauri::WebviewWindow<R>,
    id: &str,
    generation: u64,
    ticket: state::NavigationTicket,
    current_window_id: Option<String>,
) -> Result<PreparedReconnectTarget, String> {
    let bumped = teardown_devserver_connection_with_page_stop(app, state, id, false).await;
    let generation = generation.saturating_add(u64::from(bumped));
    require_connect_generation(state, id, generation)?;
    connect_devserver_at_generation(app.clone(), Arc::clone(state), id.to_string(), generation)
        .await?;
    require_connect_generation(state, id, generation)?;
    let reconnected_record = if let Some(wid) = current_window_id.as_deref() {
        match state.devserver_feed.record_for_window_id(wid) {
            Some((owner_id, record)) if owner_id == id => Some(record),
            _ => match state.devservers.get(id) {
                Some(conn) => devserver::fetch_library_windows(id, &conn)
                    .await
                    .ok()
                    .and_then(|windows| windows.into_iter().find(|r| r.window_id == wid)),
                None => None,
            },
        }
    } else {
        None
    };
    require_connect_generation(state, id, generation)?;
    if state.navigation_epoch() != ticket.navigation_epoch
        || state.committed_gen() != ticket.page_generation
    {
        return Err("a newer navigation superseded the reconnect".into());
    }
    if let Some(record) = reconnected_record {
        let prepared = mobile_auth::prepare_open_existing_window(
            app,
            state,
            id,
            &record,
            Some((generation, ticket.navigation_epoch)),
        )
        .await?;
        Ok(PreparedReconnectTarget::Remote {
            prepared: Box::new(prepared),
            generation,
        })
    } else if let Ok(home) = mobile_auth::mobile_launcher_url(state) {
        if window.url().is_ok_and(|u| same_page(&u, &home)) {
            Ok(PreparedReconnectTarget::AlreadyOnLauncher)
        } else {
            Ok(PreparedReconnectTarget::Launcher)
        }
    } else {
        Ok(PreparedReconnectTarget::AlreadyOnLauncher)
    }
}

#[tauri::command]
async fn reconnect_devserver_for_window(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    window: tauri::WebviewWindow,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    reconnect_devserver_for_window_impl(&app, state.inner(), &window).await
}

/// Tell the app that Abandon tore `id`'s connection down.
fn emit_devserver_abandon<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    id: &str,
) -> tauri::Result<()> {
    emit_to_launcher(app, Some(state), "devserver-abandon", id)
}

pub(crate) async fn abandon_devserver_for_window_impl<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    window: &tauri::WebviewWindow<R>,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    let (committed_url, entry_ticket) = state.capture_committed_url_and_ticket();
    let current = match committed_url {
        Some(url) => url,
        None => window
            .url()
            .map_err(|e| format!("reading window URL: {e}"))?,
    };
    let id = resolve_devserver_id_for_window(state, &current);
    let approved = match close_preflight::run_mobile_leave_preflight(
        state,
        window,
        entry_ticket.page_generation,
        close_preflight::ClosePreflightAction::Disconnect,
        close_preflight::NORMAL_DRAIN_MS,
        close_preflight::ActiveTransferKind::None,
        true,
    )
    .await
    {
        close_preflight::MobilePreflightDecision::Cancel { reason } => {
            return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
        }
        close_preflight::MobilePreflightDecision::Bypass { .. }
        | close_preflight::MobilePreflightDecision::ProceedUnverified => None,
        close_preflight::MobilePreflightDecision::Proceed(approved) => Some(approved),
    };
    let ticket = match state.claim_async_leave_ticket_for(entry_ticket) {
        Ok(ticket) => ticket,
        Err(_) => {
            return Ok(close_preflight::MobileLeaveOutcome::stayed(
                "navigation_changed",
            ));
        }
    };
    if mobile_auth::ensure_computers_listener_for_leave(app, state)
        .await
        .is_err()
    {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "launcher_unavailable",
        ));
    }
    if !state.navigation_ticket_matches(ticket) {
        return Ok(close_preflight::MobileLeaveOutcome::stayed(
            "navigation_changed",
        ));
    }
    let prepared = if let Some(approved) = approved {
        match close_preflight::run_mobile_commit_prepare(
            state,
            window,
            approved,
            close_preflight::ActiveTransferKind::None,
        )
        .await
        {
            close_preflight::MobileCommitPrepareOutcome::Ready(prepared) => Some(prepared),
            close_preflight::MobileCommitPrepareOutcome::Aborted { reason } => {
                return Ok(close_preflight::MobileLeaveOutcome::stayed(reason));
            }
        }
    } else {
        None
    };
    match mobile_auth::navigate_main_to_launcher_with_prepared_async(
        app,
        window,
        state,
        state::NavigationClaim::Exact(ticket),
        prepared,
        None,
        None,
    )
    .await
    {
        Ok(_) => {}
        Err(error) if error.contains("superseded") || error.contains("commit gate refused") => {
            return Ok(close_preflight::MobileLeaveOutcome::stayed(error));
        }
        Err(error) => return Err(error),
    }
    // Invalidate and spawn teardown ONLY after preflight, listener prep, and
    // navigation dispatch commit.
    if let Some(id) = id {
        state.invalidate_devserver_connect(&id);
        let task_app = app.clone();
        let task_state = Arc::clone(state);
        let teardown = tauri::async_runtime::spawn(async move {
            teardown_devserver_connection(&task_app, &task_state, &id).await;
            emit_devserver_abandon(&task_app, &task_state, &id).map(|()| id)
        });
        #[cfg(test)]
        state.abandon_teardown.lock().unwrap().replace(teardown);
        #[cfg(not(test))]
        drop(teardown);
    }
    Ok(close_preflight::MobileLeaveOutcome::Navigated)
}

#[tauri::command]
async fn abandon_devserver_for_window(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    window: tauri::WebviewWindow,
) -> Result<close_preflight::MobileLeaveOutcome, String> {
    abandon_devserver_for_window_impl(&app, state.inner(), &window).await
}

/// Re-push the launcher feed and tell the webview the serve set
/// changed, the pair every devserver state change ends with.
pub(crate) fn refresh_launcher<R: tauri::Runtime>(app: &tauri::AppHandle<R>, state: &AppState) {
    if let Some(embedded) = state.embedded() {
        embedded.signal_library_change();
    }
    let _ = emit_to_launcher(app, Some(state), serve::SERVES_CHANGED, ());
}

/// Disconnect a devserver at the person's request, or because its row was
/// removed, moved or lost trust, or a direct devserver rejected the phone's
/// token. Any connect still in flight is stopped and the connection retired
/// at the call, before its caller answers anyone, so a removed or moved row
/// already reads disconnected. The returned future reaps the control
/// terminal, unless a connect started after the call owns the row by then.
pub(crate) fn disconnect_devserver<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    id: &str,
) -> impl std::future::Future<Output = ()> + Send + 'static {
    state.invalidate_devserver_connect(id);
    retire_devserver_connection(app, state, id, true);
    let retired = state.native_policy_generation(id);
    let (app, state, id) = (app.clone(), Arc::clone(state), id.to_string());
    async move {
        if state.devserver_moved_on(&id, retired) {
            return;
        }
        #[cfg(test)]
        if let Some(probe) = DISCONNECT_CLEANUP_PROBE.with(|probe| probe.borrow_mut().take()) {
            probe();
        }
        // A connect can still commit once the check lets go of the commit
        // lock. The connection was retired at the call, so what is left
        // touches no connection, and one committed from here on stays.
        reap_devserver_control_terminal(&state, &id).await;
        refresh_launcher(&app, &state);
    }
}

#[cfg(test)]
thread_local! {
    /// Runs in a disconnect's deferred cleanup right after its check that no
    /// connect owns the row, for a test to land a connect the check missed.
    static DISCONNECT_CLEANUP_PROBE: std::cell::RefCell<Option<Box<dyn FnOnce() + Send>>> =
        const { std::cell::RefCell::new(None) };
}

/// Fully tear down a devserver connection: drop the connection, forget
/// its feed rows, and reap its control terminal, then refresh the
/// launcher. Idempotent; safe to call when the devserver is already
/// disconnected.
pub(crate) async fn teardown_devserver_connection<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    id: &str,
) {
    teardown_devserver_connection_with_page_stop(app, state, id, true).await;
}

/// Tear down a devserver connection, optionally leaving `"main"` on its
/// WireGuard-backed remote page (used by reconnect so `DisconnectOverlay`
/// stays mounted across transient failures and recovers in place).
async fn teardown_devserver_connection_with_page_stop<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    id: &str,
    stop_wireguard_page: bool,
) -> bool {
    let bumped = retire_devserver_connection(app, state, id, stop_wireguard_page);
    close_devserver_control_terminal(app, state, id).await;
    refresh_launcher(app, state);
    bumped
}

fn clear_remote_origin_version_if_unserved(
    state: &AppState,
    retired: Option<&devserver::DevserverConn>,
) {
    if let Some(conn) = retired {
        let origin = devserver::conn_base_origin(conn);
        if state.devservers.entry_for_origin(&origin).is_none() {
            state
                .remote_origin_versions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&origin);
        }
    }
}

/// The part of a teardown that waits on nothing: drop the connection and its
/// feed, take `"main"` off its page unless a reconnect keeps it, and stop a
/// WireGuard selection. Returns whether the policy generation moved.
fn retire_devserver_connection<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    id: &str,
    stop_wireguard_page: bool,
) -> bool {
    #[cfg(test)]
    if let Some(observe) = state.teardown_observed_urls.lock().unwrap().as_ref() {
        let url = app
            .get_webview_window("main")
            .and_then(|window| window.url().ok());
        let _ = observe.send(url);
    }
    let retired = state.remove_devserver(id);
    clear_remote_origin_version_if_unserved(state, retired.as_ref());
    // A full teardown takes "main" off the retired origin. A reconnect
    // leaves it there: the page recovers in place once the connection is
    // committed again, and a navigation home would supersede the reconnect.
    if stop_wireguard_page {
        navigation::leave_retired_connection(app, state, id, retired.as_ref());
    }
    let removed_wireguard = retired.is_some_and(|conn| {
        conn.gateway
            .as_ref()
            .is_some_and(|gateway| gateway.access.is_some())
    });
    // Reconnect leaves `selected_wireguard` set after dropping `state.devservers[id]`;
    // a subsequent full teardown must still stop `"main"` on the remote page.
    let selected_wireguard = stop_wireguard_page && state.has_selected_wireguard_for(id);
    let bumped = removed_wireguard || selected_wireguard;
    if bumped {
        state.bump_native_policy_generation(id);
    }
    if stop_wireguard_page {
        wireguard::stop_selected(app, state, id);
    }
    // A full teardown reaps the control terminal, so the reconnect
    // block must not outlive it: the block's invariant is that a kept
    // "process exited" terminal exists for the user to close.
    state.control_terminal_dead.lock().unwrap().remove(id);
    state.devserver_feed.set_down(id, false);
    bumped
}

pub(crate) fn require_connect_generation(
    state: &AppState,
    id: &str,
    generation: u64,
) -> Result<(), String> {
    if state.native_policy_generation(id) != generation {
        return Err("the devserver connection changed while connecting".into());
    }
    Ok(())
}

/// The roster row for a gateway devserver, refused when the roster no longer
/// lists it or when a shared row has no persisted native-trust record for its
/// exact owner and devserver. An owned row never needs trust.
fn require_rostered_native_policy(
    state: &AppState,
    gateway_id: &str,
    owner: &str,
    devserver_id: &str,
) -> Result<gateway::RosterDevserver, String> {
    let row = state
        .gateway_manager
        .roster_row(gateway_id, owner, devserver_id)
        .ok_or_else(|| "the gateway roster no longer contains this devserver".to_string())?;
    let cfg = state
        .store
        .lock()
        .unwrap()
        .get()
        .map_err(|e| e.to_string())?;
    let gateway = cfg
        .gateways
        .iter()
        .find(|gateway| gateway.id == gateway_id)
        .ok_or_else(|| format!("no gateway {gateway_id}"))?;
    if row.shared && !gateway.trusts_native(row.owner_user_id, devserver_id) {
        return Err(NATIVE_TRUST_REQUIRED.to_string());
    }
    Ok(row)
}

/// [`require_rostered_native_policy`], refused as well when the devserver's
/// native-policy generation moved past `expected_generation`, so a connect
/// that raced a trust grant or revoke stops at its next recheck.
fn require_rostered_native_policy_generation(
    state: &AppState,
    id: &str,
    gateway_id: &str,
    owner: &str,
    devserver_id: &str,
    expected_generation: u64,
) -> Result<gateway::RosterDevserver, String> {
    require_connect_generation(state, id, expected_generation)?;
    require_rostered_native_policy(state, gateway_id, owner, devserver_id)
}

/// Split the gateway proxy origin into the host and port the connection stores.
fn origin_host_port(origin: &str) -> Result<(String, u16), String> {
    let parsed =
        url::Url::parse(origin).map_err(|e| format!("invalid gateway proxy origin: {e}"))?;
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "gateway proxy origin has no host".to_string())?
        .to_string();
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| "gateway proxy origin has no port and an unknown scheme".to_string())?;
    Ok((host, port))
}

/// The name shown for a gateway devserver: its configured label, else the
/// gateway URL's host, else the proxy origin's host, else the raw gateway URL.
fn gateway_display_name(configured_label: &str, gateway_url: &str, proxy_origin: &str) -> String {
    if !configured_label.is_empty() {
        return configured_label.to_string();
    }
    url::Url::parse(gateway_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .or_else(|| {
            url::Url::parse(proxy_origin)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
        })
        .unwrap_or_else(|| gateway_url.to_string())
}

/// The runtime-independent head of a rostered-devserver connect: mint the
/// entry through the gateway with the explicit `(owner, devserver_id)` target
/// and narrate failures (a 401 runs the gateway cascade; an offline row emits
/// a devserver-sourced notice beside the failed connect).
#[cfg(test)]
async fn rostered_conn<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    id: &str,
    gateway_id: &str,
    owner: &str,
    devserver_id: &str,
) -> Result<devserver::DevserverConn, String> {
    rostered_conn_at_generation(
        app,
        state,
        id,
        gateway_id,
        owner,
        devserver_id,
        state.native_policy_generation(id),
    )
    .await
}

async fn rostered_conn_at_generation<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    id: &str,
    gateway_id: &str,
    owner: &str,
    devserver_id: &str,
    generation: u64,
) -> Result<devserver::DevserverConn, String> {
    let row = require_rostered_native_policy(state, gateway_id, owner, devserver_id)?;
    let Some(discovery) = state.gateway_manager.discovery(gateway_id) else {
        return Err("connect the gateway first - its roster supplies this devserver".into());
    };
    let row_label = row.label;
    let Some(pat) = auth::load_gateway_pat(&discovery.identity_origin)? else {
        return Err("the gateway sign-in is missing - reconnect the gateway".into());
    };
    let access = wireguard::AccessGuard::new(state, id, gateway_id, generation)?;
    let gateway = match devserver::gateway_conn_guarded(
        &discovery,
        pat.secret,
        Some(devserver::GatewayEntryTarget {
            owner_user_id: row.owner_user_id,
            owner: owner.to_string(),
            devserver_id: devserver_id.to_string(),
        }),
        access,
    )
    .await
    {
        Ok(gateway) => gateway,
        Err(devserver::GatewayEntryError::Unauthorized) => {
            // The caller holds this row's policy lock, which the cascade needs.
            // Return the refusal so the caller releases it before teardown.
            let app = app.clone();
            let state = Arc::clone(state);
            let gateway_id = gateway_id.to_string();
            tauri::async_runtime::spawn(async move {
                gateway::cascade_disconnect(
                    &app,
                    &state,
                    &gateway_id,
                    gateway::CascadeReason::Unauthorized,
                )
                .await;
            });
            return Err("the gateway sign-in is no longer valid - reconnect the gateway".into());
        }
        Err(e @ devserver::GatewayEntryError::DevserverOffline { .. }) => {
            let label = if row_label.is_empty() {
                devserver_id.chars().take(12).collect::<String>()
            } else {
                row_label.clone()
            };
            gateway::emit_notice(
                app,
                "info",
                "devserver",
                id,
                &label,
                "Devserver offline",
                &e.to_string(),
            );
            return Err(e.to_string());
        }
        Err(e) => return Err(e.to_string()),
    };
    let (host, port) = origin_host_port(&gateway.proxy_origin)?;
    let name = gateway_display_name(
        &row_label,
        &discovery.identity_origin,
        &gateway.proxy_origin,
    );
    Ok(devserver::DevserverConn {
        https: false,
        host,
        port,
        token: String::new(),
        name,
        gateway: Some(Box::new(gateway)),
    })
}

fn to_launcher_workspace(
    devserver_id: &str,
    library_id: Option<String>,
    row: devserver::DevserverWorkspaceRow,
) -> chan_server::LauncherWorkspace {
    let slug = row.prefix.trim_start_matches('/').to_string();
    chan_server::LauncherWorkspace {
        workspace_id: slug.clone(),
        path: row.path,
        status: row.status,
        error: row.error,
        label: row.label,
        on: row.on,
        library_id,
        devserver_id: Some(devserver_id.to_string()),
        prefix: slug,
    }
}

fn devserver_route_prefix(slug: &str) -> String {
    if slug.starts_with('/') {
        slug.to_string()
    } else {
        format!("/{slug}")
    }
}

async fn refresh_devserver_workspace_cache(
    state: &Arc<AppState>,
    id: &str,
    conn: &devserver::DevserverConn,
) -> Result<(), String> {
    let rows = devserver::fetch_workspaces(conn).await?;
    let library_id = state.devserver_feed.library_id_of(id);
    let mapped = rows
        .into_iter()
        .map(|r| to_launcher_workspace(id, library_id.clone(), r))
        .collect();
    state.devserver_feed.set_workspaces(id.to_string(), mapped);
    if let Some(embedded) = state.embedded() {
        embedded.signal_library_change();
    }
    Ok(())
}

pub(crate) async fn refresh_devserver_windows(
    state: &AppState,
    id: &str,
    conn: &devserver::DevserverConn,
) -> Result<(), String> {
    let windows = devserver::fetch_library_windows(id, conn).await?;
    let tmux = devserver::fetch_library_tmux(id, conn).await;
    let mut changed = state.devserver_feed.set_down(id, false);
    changed |= state.devserver_feed.replace_windows(id, windows);
    if let Ok(tmux_connections) = tmux {
        changed |= state
            .devserver_feed
            .replace_tmux_connections(id, tmux_connections);
    }
    if changed {
        if let Some(embedded) = state.embedded() {
            embedded.signal_library_change();
        }
    }
    Ok(())
}

/// Wake every connected rostered-devserver poll loop immediately after mobile
/// foreground resume so cached workspaces, windows, and tmux connections
/// refresh without waiting out the poll interval.
pub(crate) fn resync_rostered_devserver_polls(state: &AppState) {
    state.devserver_poll_resync.notify_waiters();
}

/// Whether mobile lifecycle suspension is active on either the roster poll
/// flag or the WireGuard fabric epoch, so connected-devserver polls do not
/// issue doomed background requests or mark cached rows down during sleep.
pub(crate) fn is_rostered_devserver_poll_suspended(state: &AppState) -> bool {
    gateway::is_roster_poll_suspended(state)
        || state
            .gateway_manager
            .fabric
            .get()
            .is_some_and(|fabric| fabric.resume_ticket() & 1 != 0)
}

pub(crate) fn rostered_devserver_poll_suspend_generation(state: &AppState) -> (u64, Option<u64>) {
    (
        gateway::roster_poll_suspend_generation(state),
        state
            .gateway_manager
            .fabric
            .get()
            .map(|fabric| fabric.resume_ticket() & !1),
    )
}

/// Periodically refresh a connected devserver's workspace and window lists in
/// [`DevserverFeed`], stopping cleanly once `id` is disconnected or replaced by
/// another connection in `state.devservers`, or once a direct devserver
/// rejects the phone's token, which it hands to the rejected-token hook. A
/// direct devserver has no window feed, so the window list rides this poll.
fn spawn_devserver_poll(
    state: Arc<AppState>,
    id: String,
    conn: devserver::DevserverConn,
    snapshot: Arc<std::sync::Mutex<state::DevserverWindowSnapshot>>,
    initial_ws: Vec<devserver::DevserverWorkspaceRow>,
    cancel: tokio_util::sync::CancellationToken,
) {
    const POLL: std::time::Duration = std::time::Duration::from_secs(5);
    #[cfg(test)]
    let test_scope = devserver::capture_test_wireguard_scope();
    let task = async move {
        let initial_lib = state.devserver_feed.library_id_of(&id);
        let mut last_ws = Some((initial_ws, initial_lib));
        let mut resync = std::pin::pin!(state.devserver_poll_resync.notified());
        resync.as_mut().enable();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(POLL) => {}
                _ = &mut resync => {}
            }
            resync.set(state.devserver_poll_resync.notified());
            resync.as_mut().enable();
            if cancel.is_cancelled() || !state.devservers.is_same_conn(&id, &conn) {
                return;
            }
            if is_rostered_devserver_poll_suspended(&state) {
                continue;
            }
            let suspend_gen = rostered_devserver_poll_suspend_generation(&state);
            let ws_res = devserver::fetch_workspaces(&conn).await;
            let feed_open = snapshot.lock().unwrap().feed_open;
            let (win_res, tmux_res) = if ws_res.is_ok() && !feed_open {
                (
                    Some(devserver::fetch_library_windows(&id, &conn).await),
                    Some(devserver::fetch_library_tmux(&id, &conn).await),
                )
            } else {
                (None, None)
            };
            if cancel.is_cancelled() || !state.devservers.is_same_conn(&id, &conn) {
                return;
            }
            let mut changed = false;
            match ws_res {
                Ok(rows) => {
                    if state.devserver_feed.set_down(&id, false) {
                        changed = true;
                    }
                    if let Some(Ok(windows)) = win_res {
                        let mut snap = snapshot.lock().unwrap();
                        if !snap.feed_open {
                            if let Some(lib_id) = windows.first().map(|w| w.library_id.clone()) {
                                state.devserver_feed.seed_library_id(id.clone(), lib_id);
                            }
                            if snap.windows != windows {
                                snap.windows = windows;
                                changed = true;
                            }
                        }
                    }
                    if let Some(Ok(tmux_connections)) = tmux_res {
                        let needs_library_id = state
                            .devserver_feed
                            .library_id_of(&id)
                            .as_deref()
                            .unwrap_or("")
                            .is_empty();
                        let mut snap = snapshot.lock().unwrap();
                        if !snap.feed_open {
                            if needs_library_id {
                                if let Some(lib_id) = tmux_connections
                                    .first()
                                    .map(|t| t.library_id.clone())
                                    .filter(|lib_id| !lib_id.is_empty())
                                {
                                    state.devserver_feed.seed_library_id(id.clone(), lib_id);
                                }
                            }
                            if snap.tmux_connections != tmux_connections {
                                snap.tmux_connections = tmux_connections;
                                changed = true;
                            }
                        }
                    }
                    let library_id = state.devserver_feed.library_id_of(&id);
                    let key = (rows.clone(), library_id.clone());
                    if last_ws.as_ref() != Some(&key) {
                        let mapped = rows
                            .into_iter()
                            .map(|r| to_launcher_workspace(&id, library_id.clone(), r))
                            .collect();
                        state.devserver_feed.set_workspaces(id.clone(), mapped);
                        last_ws = Some(key);
                        changed = true;
                    }
                }
                Err(e) => {
                    if is_rostered_devserver_poll_suspended(&state)
                        || rostered_devserver_poll_suspend_generation(&state) != suspend_gen
                    {
                        tracing::debug!(
                            devserver = %id,
                            error = %e,
                            "ignoring devserver workspace poll failure across background suspension"
                        );
                        continue;
                    }
                    if conn.gateway.is_none() && devserver::is_direct_token_rejection(&e) {
                        // A rotated or reset token stays rejected: stop
                        // polling with it, and let the hook tell the person
                        // and disconnect the row.
                        tracing::warn!(devserver = %id, "direct devserver rejected the phone's token");
                        state.devserver_feed.set_down(&id, true);
                        if let Some(embedded) = state.embedded() {
                            embedded.signal_library_change();
                        }
                        if let Some(hook) = state.devserver_token_rejected_hook.get() {
                            hook(&id, &e);
                        }
                        #[cfg(test)]
                        state.devserver_poll_processed.notify_one();
                        return;
                    }
                    tracing::debug!(
                        devserver = %id,
                        error = %e,
                        "polling devserver workspaces failed"
                    );
                    if state.devserver_feed.set_down(&id, true) {
                        changed = true;
                    }
                }
            }
            if changed {
                if let Some(embedded) = state.embedded() {
                    embedded.signal_library_change();
                }
            }
            #[cfg(test)]
            state.devserver_poll_processed.notify_one();
        }
    };
    #[cfg(test)]
    if let Some(scope) = test_scope {
        tauri::async_runtime::spawn(scope.run(task));
        return;
    }
    tauri::async_runtime::spawn(task);
}

/// Connect one devserver row: a rostered gateway devserver (a synthesized
/// `gw:` row) through its gateway ([`connect_rostered_devserver_inner`]), any
/// other row directly at the address saved with it
/// ([`connect_direct_devserver_inner`]).
pub(crate) async fn connect_devserver<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: Arc<AppState>,
    id: String,
) -> Result<(), String> {
    let generation = state.native_policy_generation(&id);
    connect_devserver_at_generation(app, state, id, generation).await
}

async fn connect_devserver_at_generation<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: Arc<AppState>,
    id: String,
    generation: u64,
) -> Result<(), String> {
    let rostered = gateway::parse_synthesized_id(&id);
    let Some(cancel) = state.begin_devserver_connect(&id, generation)? else {
        return Ok(());
    };
    struct ConnectingGuard<R: tauri::Runtime> {
        app: tauri::AppHandle<R>,
        state: Arc<AppState>,
        id: String,
        cancel: Arc<tokio_util::sync::CancellationToken>,
    }
    impl<R: tauri::Runtime> Drop for ConnectingGuard<R> {
        fn drop(&mut self) {
            self.state.finish_devserver_connect(&self.id, &self.cancel);
            refresh_launcher(&self.app, &self.state);
        }
    }
    let _connecting = ConnectingGuard {
        app: app.clone(),
        state: Arc::clone(&state),
        id: id.clone(),
        cancel: Arc::clone(&cancel),
    };
    refresh_launcher(&app, &state);
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("devserver connection was canceled".into()),
        result = async {
            match &rostered {
                Some((gateway_id, owner, devserver_id)) => {
                    connect_rostered_devserver_inner(
                        &app,
                        &state,
                        &id,
                        gateway_id,
                        owner,
                        devserver_id,
                        generation,
                    )
                    .await
                }
                None => connect_direct_devserver_inner(&app, &state, &id, generation).await,
            }
        } => result,
    };
    if cancel.is_cancelled() {
        return Err("devserver connection was canceled".into());
    }
    result
}

/// Connect one rostered gateway devserver: enforce native trust policy across
/// every async seam, mint the exact-origin runtime capability grant, install
/// the WebView session cookies, authenticate the proxy by fetching workspaces
/// (plus best-effort windows, colour, and host OS), populate
/// [`DevserverFeed`], and start the window feed and the poll loop.
async fn connect_rostered_devserver_inner<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    id: &str,
    gateway_id: &str,
    owner: &str,
    devserver_id: &str,
    policy_generation: u64,
) -> Result<(), String> {
    let policy_lock = state.native_policy_lock(id);
    let _policy_guard = policy_lock.lock().await;
    require_connect_generation(state, id, policy_generation)?;
    if state.devservers.is_connected(id) {
        return Ok(());
    }
    let recheck = || {
        require_rostered_native_policy_generation(
            state,
            id,
            gateway_id,
            owner,
            devserver_id,
            policy_generation,
        )
    };
    recheck()?;
    let conn = rostered_conn_at_generation(
        app,
        state,
        id,
        gateway_id,
        owner,
        devserver_id,
        policy_generation,
    )
    .await?;

    let proxy_origin = conn
        .gateway
        .as_ref()
        .expect("rostered connections are gateway-backed")
        .proxy_origin
        .clone();
    recheck()?;
    conn.gateway
        .as_ref()
        .expect("gateway connection")
        .require_access()?;
    runtime_capability::mint_exact_origin_grant(app, &proxy_origin)
        .map_err(|e| format!("granting native access for this devserver failed: {e}"))?;
    recheck()?;
    devserver::install_gateway_webview_session(app, &conn, None)
        .map_err(|e| format!("installing gateway WebView session: {e}"))?;

    let rows = devserver::fetch_workspaces(&conn)
        .await
        .map_err(|e| format!("authenticating gateway devserver proxy: {e}"))?;
    recheck()?;

    let windows = match devserver::fetch_library_windows(id, &conn).await {
        Ok(windows) => windows,
        Err(e) => {
            tracing::debug!(
                devserver = %id,
                error = %e,
                "eager gateway library windows fetch failed; the poll loop will retry",
            );
            Vec::new()
        }
    };
    recheck()?;

    let tmux_connections = match devserver::fetch_library_tmux(id, &conn).await {
        Ok(tmux_connections) => tmux_connections,
        Err(e) => {
            tracing::debug!(
                devserver = %id,
                error = %e,
                "eager gateway library tmux fetch failed; the poll loop will retry",
            );
            Vec::new()
        }
    };
    recheck()?;

    let color = match devserver::fetch_local_color(&conn).await {
        Ok(color) => Some(color),
        Err(e) => {
            tracing::debug!(
                devserver = %id,
                error = %e,
                "eager gateway pane-colour seed failed",
            );
            None
        }
    };
    recheck()?;

    let host_os = match devserver::fetch_gateway_host_os(&conn).await {
        Ok(os) => Some(os),
        Err(e) => {
            tracing::debug!(
                devserver = %id,
                error = %e,
                "gateway OS seed failed; the machine icon stays neutral",
            );
            None
        }
    };
    recheck()?;

    #[cfg(test)]
    let commit_gate = state.connect_before_commit.lock().unwrap().clone();
    #[cfg(test)]
    if let Some((entered, release)) = commit_gate {
        entered.notify_one();
        release.notified().await;
    }
    let library_id = library_id_from_records(&windows, &tmux_connections);
    let fetched = FetchedDevserver {
        rows,
        windows,
        tmux_connections,
        library_id,
        os: host_os.map(|os| (os, None)),
        color,
    };
    let (snapshot, cancel) =
        commit_devserver_connection(state, id, policy_generation, &conn, &fetched)?;
    #[cfg(test)]
    let after_commit_gate = state.connect_after_commit.lock().unwrap().clone();
    #[cfg(test)]
    if let Some((entered, release)) = after_commit_gate {
        entered.notify_one();
        release.notified().await;
    }
    window_feed::spawn_rostered_devserver_feed(
        Arc::clone(state),
        id.to_string(),
        conn.clone(),
        Arc::clone(&snapshot),
        cancel.clone(),
    );
    spawn_devserver_poll(
        Arc::clone(state),
        id.to_string(),
        conn,
        snapshot,
        fetched.rows,
        cancel,
    );
    Ok(())
}

/// Tell the person a direct devserver rejected the phone's token and
/// disconnect its row, so the connect after they paste the new token starts
/// fresh. The boot's rejected-token hook runs this. A row removed meanwhile
/// gets no notice: the removal already tore it down.
pub(crate) async fn reject_direct_devserver_token<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    id: &str,
    message: &str,
) {
    let row = state
        .store
        .lock()
        .unwrap()
        .get()
        .ok()
        .and_then(|cfg| cfg.devservers.into_iter().find(|d| d.id == id));
    if let Some(row) = row {
        notify_launcher(
            app,
            state,
            gateway::LauncherNotice::new(
                "error",
                "devserver",
                id,
                &config::devserver_name(&row),
                "Devserver token rejected",
                message,
            ),
        );
    }
    disconnect_devserver(app, state, id).await;
}

/// Grant a direct devserver's pages the app's native commands when its
/// address earns them ([`devserver::direct_origin_may_call_native`]): an https
/// address on another machine, the only kind a connect accepts.
fn grant_direct_origin<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    conn: &devserver::DevserverConn,
) -> Result<(), String> {
    if devserver::direct_origin_may_call_native(conn) {
        runtime_capability::mint_exact_origin_grant(app, &devserver::conn_base_origin(conn))
            .map_err(|e| format!("granting native access for this devserver failed: {e}"))?;
    }
    Ok(())
}

/// Drop the token flag of the direct devserver row `id`, whose token the
/// platform store turned out not to hold, so the launcher stops reporting one
/// and an edit can paste it again. Only a row still flagged changes. The
/// caller holds the registry's write lock from the read that found none, so
/// no edit has stored a token since. A failed read or save leaves the flag
/// for a later connect to drop.
fn forget_missing_direct_token(state: &AppState, id: &str) {
    let mut store = state.store.lock().unwrap();
    let mut cfg = match store.get() {
        Ok(cfg) => cfg,
        Err(error) => {
            tracing::warn!(devserver = %id, %error, "reading the config to drop a missing token's flag failed");
            return;
        }
    };
    let Some(ds) = cfg
        .devservers
        .iter_mut()
        .find(|d| d.id == id && d.token_stored)
    else {
        return;
    };
    ds.token_stored = false;
    if let Err(error) = store.save(&cfg) {
        tracing::warn!(devserver = %id, %error, "saving a missing token's flag failed");
    }
}

/// The address and bearer token a connect sends to the direct devserver row
/// `id`, read together under the registry's write lock
/// ([`config::ConfigStore::direct_token_writes`]). The token is keyed by the
/// row id, not its address, and an edit that moves the row to another origin
/// holds that lock from storing the new origin's token to saving the new
/// address, so a token read outside it can belong to an address the config
/// does not name yet. The config lock is held only to read the row and to
/// drop its flag ([`forget_missing_direct_token`]), never across the
/// platform store call. Can block on the platform store and on an edit in
/// flight, so a connect runs it off its task.
fn direct_devserver_target(state: &AppState, id: &str) -> Result<(String, String), String> {
    let writes = state.store.lock().unwrap().direct_token_writes();
    let _writes = writes.lock().unwrap();
    let (url, legacy_token, token_stored) = {
        let cfg = state
            .store
            .lock()
            .unwrap()
            .get()
            .map_err(|e| e.to_string())?;
        let ds = cfg
            .devservers
            .iter()
            .find(|d| d.id == id)
            .ok_or_else(|| format!("no devserver {id}"))?;
        (ds.url.clone(), ds.token.trim().to_string(), ds.token_stored)
    };
    // A row the start could not migrate still carries its token in the
    // config; every other row's token is in the platform store.
    if !token_stored {
        return Ok((url, legacy_token));
    }
    match auth::load_direct_token(id) {
        Ok(Some(token)) => Ok((url, token.trim().to_string())),
        Ok(None) => {
            forget_missing_direct_token(state, id);
            Ok((url, String::new()))
        }
        Err(error) => {
            tracing::warn!(devserver = %id, %error, "reading a devserver token from the platform store failed");
            Err("devserver token unavailable".into())
        }
    }
}

/// Connect a devserver saved by address, as the person typed or pasted it:
/// no connect script runs on a phone, so the devserver must already be
/// reachable, at an https address on another machine such as the one
/// `tailscale serve` gives it, and the token must have come with the address.
/// Refuse any other address before sending anything
/// ([`devserver::direct_address_refusal`]). Probe its health, check its
/// protocol, authenticate by fetching its workspaces (plus best-effort
/// windows, tmux connections and colour), grant its pages the app's native
/// commands ([`grant_direct_origin`]), populate [`DevserverFeed`], and start
/// the poll loop, which carries its window list.
async fn connect_direct_devserver_inner<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    id: &str,
    policy_generation: u64,
) -> Result<(), String> {
    let policy_lock = state.native_policy_lock(id);
    let _policy_guard = policy_lock.lock().await;
    require_connect_generation(state, id, policy_generation)?;
    if state.devservers.is_connected(id) {
        return Ok(());
    }
    // The platform store read may block for seconds, and the write lock
    // waits for an edit in flight, so both run off this task; the lock is
    // released before anything goes over the network.
    let (url, token) = {
        let row = id.to_string();
        let shared = Arc::clone(state);
        tokio::task::spawn_blocking(move || direct_devserver_target(&shared, &row))
            .await
            .map_err(|e| format!("reading the devserver token failed: {e}"))??
    };
    let mut conn = devserver::direct_conn(&url, &token)?;
    if let Some(refusal) = devserver::direct_address_refusal(&conn) {
        #[cfg(test)]
        let admitted = state
            .admit_loopback_direct_for_test
            .load(std::sync::atomic::Ordering::SeqCst)
            && devserver::is_this_device_host(&conn.host);
        #[cfg(not(test))]
        let admitted = false;
        if !admitted {
            return Err(refusal);
        }
    }
    if token.is_empty() {
        return Err("this devserver has no token: edit it and paste its https address with `?t=<token>`, the token `chan devserver status --url` prints".into());
    }
    let info = devserver::fetch_devserver_info(&conn).await?;
    require_connect_generation(state, id, policy_generation)?;
    if info.protocol != chan_server::devserver_api::DEVSERVER_API_PROTOCOL {
        return Err(format!(
            "the devserver speaks management protocol {} and this app speaks {}; update whichever is older",
            info.protocol,
            chan_server::devserver_api::DEVSERVER_API_PROTOCOL
        ));
    }
    if !info.host_label.trim().is_empty() {
        conn.name = info.host_label.clone();
    }
    let rows = devserver::fetch_workspaces(&conn)
        .await
        .map_err(|e| format!("authenticating with the devserver: {e}"))?;
    require_connect_generation(state, id, policy_generation)?;
    let windows = devserver::fetch_library_windows(id, &conn)
        .await
        .unwrap_or_else(|e| {
            tracing::debug!(devserver = %id, error = %e, "eager library windows fetch failed; the poll loop will retry");
            Vec::new()
        });
    let tmux_connections = devserver::fetch_library_tmux(id, &conn)
        .await
        .unwrap_or_else(|e| {
            tracing::debug!(devserver = %id, error = %e, "eager library tmux fetch failed; the poll loop will retry");
            Vec::new()
        });
    let color = devserver::fetch_local_color(&conn)
        .await
        .map_err(|e| tracing::debug!(devserver = %id, error = %e, "eager pane-colour seed failed"))
        .ok();
    require_connect_generation(state, id, policy_generation)?;
    grant_direct_origin(app, &conn)?;
    let library_id = Some(info.library_id.clone())
        .filter(|lib_id| !lib_id.is_empty())
        .or_else(|| library_id_from_records(&windows, &tmux_connections));
    let os = Some(info.os.clone())
        .filter(|os| !os.is_empty())
        .map(|os| (os, info.pretty_name.clone()));
    let fetched = FetchedDevserver {
        rows,
        windows,
        tmux_connections,
        library_id,
        os,
        color,
    };
    #[cfg(test)]
    let commit_gate = state.connect_before_commit.lock().unwrap().clone();
    #[cfg(test)]
    if let Some((entered, release)) = commit_gate {
        entered.notify_one();
        release.notified().await;
    }
    let (snapshot, cancel) =
        commit_devserver_connection(state, id, policy_generation, &conn, &fetched)?;
    let devserver_version = info.devserver_version.trim();
    if !devserver_version.is_empty() {
        state.record_remote_origin_version(
            devserver::conn_base_origin(&conn),
            devserver_version.to_string(),
        );
    }
    spawn_devserver_poll(
        Arc::clone(state),
        id.to_string(),
        conn,
        snapshot,
        fetched.rows,
        cancel,
    );
    Ok(())
}

/// What a connect fetched from a devserver, before it is committed.
struct FetchedDevserver {
    rows: Vec<devserver::DevserverWorkspaceRow>,
    windows: Vec<chan_server::WindowRecord>,
    tmux_connections: Vec<chan_server::TmuxConnectionRecord>,
    library_id: Option<String>,
    /// The host's OS family and its human name, for the machine icon.
    os: Option<(String, Option<String>)>,
    /// The pane colour, when its fetch answered.
    color: Option<Option<String>>,
}

/// The devserver library's id as its window or tmux records carry it.
fn library_id_from_records(
    windows: &[chan_server::WindowRecord],
    tmux_connections: &[chan_server::TmuxConnectionRecord],
) -> Option<String> {
    windows
        .first()
        .map(|w| w.library_id.clone())
        .filter(|lib_id| !lib_id.is_empty())
        .or_else(|| {
            tmux_connections
                .first()
                .map(|t| t.library_id.clone())
                .filter(|lib_id| !lib_id.is_empty())
        })
}

/// Make `conn` the live connection for `id` and fill [`DevserverFeed`] with
/// what the connect fetched, in one step under the native policy generation
/// the connect began at, so a newer connect or a teardown supersedes it whole.
/// Answers the window snapshot the loops share and their cancel token.
fn commit_devserver_connection(
    state: &Arc<AppState>,
    id: &str,
    policy_generation: u64,
    conn: &devserver::DevserverConn,
    fetched: &FetchedDevserver,
) -> Result<
    (
        Arc<std::sync::Mutex<state::DevserverWindowSnapshot>>,
        tokio_util::sync::CancellationToken,
    ),
    String,
> {
    state
        .at_native_policy_generation(id, policy_generation, || {
            state.devservers.set(id.to_string(), conn.clone());
            state.devserver_feed.set_down(id, false);
            if let Some(lib_id) = fetched.library_id.clone() {
                state.devserver_feed.seed_library_id(id.to_string(), lib_id);
            }
            let snapshot = Arc::new(std::sync::Mutex::new(state::DevserverWindowSnapshot {
                windows: fetched.windows.clone(),
                tmux_connections: fetched.tmux_connections.clone(),
                health: Default::default(),
                feed_open: false,
            }));
            state
                .devserver_feed
                .register_windows(id.to_string(), Arc::clone(&snapshot));
            let library_id = state.devserver_feed.library_id_of(id);
            let mapped = fetched
                .rows
                .iter()
                .cloned()
                .map(|r| to_launcher_workspace(id, library_id.clone(), r))
                .collect();
            state.devserver_feed.set_workspaces(id.to_string(), mapped);
            if let Some((os, pretty_name)) = fetched.os.clone() {
                state
                    .devserver_feed
                    .seed_os(id.to_string(), os, pretty_name);
            }
            if let Some(color) = fetched.color.clone() {
                state.devserver_feed.set_color(id.to_string(), color);
            }
            let cancel = state.replace_devserver_cancel(id);
            (snapshot, cancel)
        })
        .ok_or_else(|| "the devserver connection was superseded".to_string())
}

/// Persist native trust for a shared gateway devserver and bump its policy
/// generation so an in-flight connect rechecks. An owned devserver is refused:
/// it never needs trust.
async fn grant_devserver_native_trust(
    app: &tauri::AppHandle,
    state: &Arc<AppState>,
    id: &str,
) -> Result<(), String> {
    let (gateway_id, owner, devserver_id) = gateway::parse_synthesized_id(id)
        .ok_or_else(|| "native trust is only available for gateway devservers".to_string())?;
    let policy_lock = state.native_policy_lock(id);
    let _policy_guard = policy_lock.lock().await;
    let row = state
        .gateway_manager
        .roster_row(&gateway_id, &owner, &devserver_id)
        .ok_or_else(|| "the gateway roster no longer contains this devserver".to_string())?;
    if !row.shared {
        return Err("owned devservers do not require native trust".to_string());
    }
    config::set_native_trust(
        &state.store,
        &gateway_id,
        row.owner_user_id,
        &owner,
        &devserver_id,
        true,
    )?;
    state.bump_native_policy_generation(id);
    refresh_launcher(app, state);
    Ok(())
}

/// Withdraw native trust from a shared gateway devserver, bump its policy
/// generation, and tear down its live connection, which was admitted under the
/// trust being withdrawn.
async fn revoke_devserver_native_trust<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    id: &str,
) -> Result<(), String> {
    let (gateway_id, owner, devserver_id) = gateway::parse_synthesized_id(id)
        .ok_or_else(|| "native trust is only available for gateway devservers".to_string())?;
    let policy_lock = state.native_policy_lock(id);
    let _policy_guard = policy_lock.lock().await;
    let row = state
        .gateway_manager
        .roster_row(&gateway_id, &owner, &devserver_id)
        .ok_or_else(|| "the gateway roster no longer contains this devserver".to_string())?;
    if !row.shared {
        return Err("owned devservers do not carry revocable native trust".to_string());
    }
    config::set_native_trust(
        &state.store,
        &gateway_id,
        row.owner_user_id,
        &owner,
        &devserver_id,
        false,
    )?;
    state.bump_native_policy_generation(id);
    crate::teardown_devserver_connection(app, state, id).await;
    refresh_launcher(app, state);
    Ok(())
}

/// The user explicitly closed the control terminal window. Reaping the
/// registry row and refreshing the launcher removes it cleanly.
pub(crate) async fn close_devserver_control_terminal<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    id: &str,
) {
    let was_connected = state.devservers.is_connected(id);
    if was_connected {
        let retired = state.remove_devserver(id);
        clear_remote_origin_version_if_unserved(state, retired.as_ref());
        navigation::leave_retired_connection(app, state, id, retired.as_ref());
    }
    reap_devserver_control_terminal(state, id).await;
}

/// Reap `id`'s control terminal and lift its reconnect block, leaving any
/// connection alone.
async fn reap_devserver_control_terminal(state: &AppState, id: &str) {
    // Closing a dead control terminal (the user read the death
    // reason) clears the reconnect block: the devserver is now ready
    // to connect again.
    state.control_terminal_dead.lock().unwrap().remove(id);
    state.control_terminal_runs.lock().unwrap().remove(id);
    let label = format!("control-terminal-{id}");
    state.remove_buried(&label);
    if let Some(embedded) = state.embedded() {
        embedded.reap_control_window(&label).await;
        embedded.signal_library_change();
    }
}

pub(crate) async fn discard_devserver_window_in_state_with_policy(
    state: &AppState,
    window_id: &str,
    policy: chan_server::CloseOpPolicy,
) -> Result<chan_server::CloseOutcome, String> {
    let Some((devserver_id, record)) = state
        .devserver_feed
        .record_for_window_id(window_id)
        .or_else(|| state.devserver_feed.record_for_native_label(window_id))
    else {
        return Ok(chan_server::CloseOutcome::NotFound);
    };
    let Some(conn) = state.devservers.get(&devserver_id) else {
        return Err(format!("devserver {devserver_id} is not connected"));
    };
    let outcome =
        devserver::discard_library_window_with_policy(&conn, &record.window_id, policy).await?;
    if let Err(error) = refresh_devserver_windows(state, &devserver_id, &conn).await {
        tracing::warn!(
            devserver = %devserver_id,
            %error,
            "refreshing devserver windows after discard failed"
        );
    }
    Ok(outcome)
}

#[cfg(test)]
pub(crate) async fn discard_devserver_window_in_state(
    state: &AppState,
    window_id: &str,
) -> Result<bool, String> {
    discard_devserver_window_in_state_with_policy(
        state,
        window_id,
        chan_server::CloseOpPolicy::InteractiveAllowTerminals,
    )
    .await
    .map(|outcome| outcome == chan_server::CloseOutcome::Removed)
}

pub(crate) async fn discard_devserver_window_by_id(
    app: &tauri::AppHandle,
    window_id: &str,
    policy: chan_server::CloseOpPolicy,
) -> Result<chan_server::CloseOutcome, String> {
    let state = app.state::<Arc<AppState>>();
    discard_devserver_window_in_state_with_policy(state.inner(), window_id, policy).await
}

/// Open a devserver workspace in the single webview: mint the window
/// record on the devserver's library, resolve the tenant URL through
/// the validated entry exchange, reinstall the gateway session
/// cookies, then navigate. Reached over the desktop bridge from the
/// launcher's `workspaces/open` route.
pub(crate) async fn open_devserver_workspace_impl(
    state: &Arc<AppState>,
    id: String,
    path: String,
    start_terminal: bool,
) -> Result<(), String> {
    mobile_auth::mobile_open_devserver(
        state,
        &id,
        chan_server::WindowKind::Workspace,
        Some(path),
        start_terminal,
    )
    .await
}

/// Mint a standalone terminal window on a connected devserver's
/// library and navigate the single webview to it (the launcher's
/// per-devserver New Terminal button). Reached over the desktop
/// bridge from the launcher's per-devserver `terminal` route.
pub(crate) async fn open_devserver_terminal_impl(
    state: &Arc<AppState>,
    id: String,
) -> Result<(), String> {
    mobile_auth::mobile_open_devserver(state, &id, chan_server::WindowKind::Terminal, None, false)
        .await
}

/// Forget (unmount) a workspace on a connected devserver via its management
/// API. Reached over the desktop bridge from the launcher's
/// `workspaces/{prefix}` DELETE route.
pub(crate) async fn forget_devserver_workspace_impl(
    state: &Arc<AppState>,
    id: String,
    prefix: String,
    force: bool,
) -> Result<chan_server::SetWorkspaceOnOutcome, String> {
    let conn = state
        .devservers
        .get(&id)
        .ok_or_else(|| format!("devserver {id} is not connected"))?;
    match devserver::forget_workspace(&conn, &devserver_route_prefix(&prefix), force).await {
        Ok(()) => {
            if let Err(e) = refresh_devserver_workspace_cache(state, &id, &conn).await {
                tracing::warn!(
                    devserver = %id,
                    error = %e,
                    "refreshing devserver workspaces after forget failed"
                );
            }
            Ok(chan_server::SetWorkspaceOnOutcome::Done { workspace: None })
        }
        Err(devserver::SetWorkspaceOnError::ActiveTerminals { active_terminals }) => {
            Ok(chan_server::SetWorkspaceOnOutcome::NeedsForce { active_terminals })
        }
        Err(devserver::SetWorkspaceOnError::Refused { message })
        | Err(devserver::SetWorkspaceOnError::Other { message }) => Err(message),
    }
}

/// Set a registered devserver workspace on or off, distinct from Forget
/// ([`forget_devserver_workspace_impl`]). Reached over the desktop bridge from
/// the launcher's `workspaces/on|off` routes.
pub(crate) async fn set_devserver_workspace_on_impl(
    state: &Arc<AppState>,
    id: String,
    prefix: String,
    on: bool,
    force: bool,
) -> Result<chan_server::SetWorkspaceOnOutcome, String> {
    let conn = state
        .devservers
        .get(&id)
        .ok_or_else(|| format!("devserver {id} is not connected"))?;
    match devserver::set_workspace_on(&conn, &devserver_route_prefix(&prefix), on, force).await {
        Ok(row) => {
            if let Err(e) = refresh_devserver_workspace_cache(state, &id, &conn).await {
                tracing::warn!(
                    devserver = %id,
                    error = %e,
                    "refreshing devserver workspaces after toggle failed"
                );
            }
            let workspace = if on {
                row.map(|row| {
                    to_launcher_workspace(&id, state.devserver_feed.library_id_of(&id), row)
                })
            } else {
                None
            };
            Ok(chan_server::SetWorkspaceOnOutcome::Done { workspace })
        }
        Err(devserver::SetWorkspaceOnError::ActiveTerminals { active_terminals }) => {
            Ok(chan_server::SetWorkspaceOnOutcome::NeedsForce { active_terminals })
        }
        Err(devserver::SetWorkspaceOnError::Refused { message })
        | Err(devserver::SetWorkspaceOnError::Other { message }) => Err(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;
    use tauri::Listener;
    use tracing_subscriber::prelude::*;

    #[test]
    fn default_filter_enables_shared_info_events() {
        let subscriber = tracing_subscriber::registry().with(default_log_filter());
        tracing::subscriber::with_default(subscriber, || {
            assert!(tracing::enabled!(tracing::Level::INFO));
            assert!(!tracing::enabled!(target: "unrelated_crate", tracing::Level::INFO));
            assert_eq!(
                tracing::enabled!(target: "chan_wireguard::proxy", tracing::Level::INFO),
                cfg!(feature = "diagnostic-log")
            );
            assert_eq!(
                tracing::enabled!(target: "chan_wireguard::wake", tracing::Level::INFO),
                cfg!(feature = "diagnostic-log")
            );
            assert!(!tracing::enabled!(target: "chan_wireguard::endpoint", tracing::Level::INFO));
        });
    }

    #[test]
    fn cookie_writer_for_origin_holds_only_its_origin_until_guard_drop() {
        let app = runtime_capability::tests::mock_mobile_app();
        assert!(cookie_writer_for_origin(app.handle(), "https://a.example")
            .unwrap_err()
            .contains("cookie state is unavailable"));
        let (_dir, state) = test_state();
        app.manage(state);
        let first = cookie_writer_for_origin(app.handle(), "https://a.example").unwrap();
        assert!(cookie_writer_for_origin(app.handle(), "https://a.example")
            .unwrap_err()
            .contains("previous gateway cookie write"));
        let other = cookie_writer_for_origin(app.handle(), "https://b.example").unwrap();
        drop(first);
        let same = cookie_writer_for_origin(app.handle(), "https://a.example").unwrap();
        drop((same, other));
    }

    #[tokio::test]
    async fn fake_platform_installs_cookies_and_failed_page_stop_still_returns_home() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let fake = Arc::new(platform::FakePlatform::default());
        state
            .platform
            .set(fake.clone())
            .map_err(|_| "already installed")
            .unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        let origin = "https://fake-mobile.example";
        let gateway = devserver::GatewayConn::new(
            origin.into(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.into(),
            "fake-pat".into(),
        );
        gateway.seed_fresh_session_for_test("fake-csrf");
        let conn = devserver::DevserverConn {
            https: false,
            host: "fake-mobile.example".into(),
            port: 443,
            token: String::new(),
            name: "fake".into(),
            gateway: Some(Box::new(gateway)),
        };
        devserver::install_gateway_webview_session(app.handle(), &conn, Some("main")).unwrap();
        assert_eq!(
            fake.calls.lock().unwrap()[0],
            format!("cookies:{origin}:test-gate:fake-csrf")
        );

        let remote: url::Url = format!("{origin}/notes").parse().unwrap();
        main.navigate(remote.clone()).unwrap();
        state.set_committed_url_for_test(Some(remote));
        wireguard::select_for_test(&state, "gw:fake", origin);
        state.bump_native_policy_generation("gw:fake");
        fake.fail_stop
            .store(true, std::sync::atomic::Ordering::Relaxed);
        wireguard::stop_selected(app.handle(), &state, "gw:fake");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !same_page(&main.url().unwrap(), &home) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("failed native stop still returns home");
        assert!(fake
            .calls
            .lock()
            .unwrap()
            .contains(&"stop:main".to_string()));
        assert_eq!(main_is_launcher(app.handle()), Ok(true));
    }

    #[tokio::test]
    async fn forced_wireguard_return_parks_without_listener_proof() {
        let (_dir, state) = test_state();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let origin = "https://proxy.example.test";
        let main = runtime_capability::tests::window_at(&app, "main", &format!("{origin}/notes"));
        wireguard::select_for_test(&state, "gw:unproved", origin);
        state.bump_native_policy_generation("gw:unproved");

        wireguard::stop_selected(app.handle(), &state, "gw:unproved");

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while main.url().unwrap().scheme() != "data" {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("forced return must open the native unavailable page");
        state.cancel_listener_recovery();
    }

    /// A WireGuard page stopped without listener proof leaves `"main"` on the
    /// native Computers page recorded as shown, and forgets the remote origin
    /// it left, as every other return home does.
    #[tokio::test]
    async fn a_forced_wireguard_return_without_listener_proof_records_the_computers_page() {
        let (_dir, state) = test_state();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let origin = "https://proxy-unproved.example.test";
        let page = format!("{origin}/notes");
        let main = runtime_capability::tests::window_at(&app, "main", &page);
        state.set_committed_url_for_test(Some(page.parse().unwrap()));
        mobile_auth::record_last_remote_origin(&state, origin, "gw:unproved-home");
        wireguard::select_for_test(&state, "gw:unproved-home", origin);
        state.bump_native_policy_generation("gw:unproved-home");

        wireguard::stop_selected(app.handle(), &state, "gw:unproved-home");

        let computers = computers_unavailable_url();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while state.committed_url().as_ref() != Some(&computers) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the Computers page is recorded as shown");
        assert_eq!(main.url().unwrap(), computers);
        assert!(state.last_remote_origin_snapshot().is_none());
        state.cancel_listener_recovery();
    }

    /// A connect that commits after a disconnect's deferred cleanup found the
    /// row idle keeps its connection: the cleanup retires no connection.
    #[tokio::test]
    async fn a_connect_committed_during_a_disconnects_cleanup_keeps_its_connection() {
        let (_dir, state) = test_state();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let address = "https://cleanup.tail1234.ts.net";
        state.devservers.set(
            "tail".into(),
            devserver::direct_conn(address, "old").unwrap(),
        );

        let cleanup = disconnect_devserver(app.handle(), &state, "tail");
        assert!(!state.devservers.is_connected("tail"));
        let connect = Arc::clone(&state);
        DISCONNECT_CLEANUP_PROBE.with(|probe| {
            *probe.borrow_mut() = Some(Box::new(move || {
                let generation = connect.native_policy_generation("tail");
                let attempt = connect
                    .begin_devserver_connect("tail", generation)
                    .unwrap()
                    .expect("a connect begins after the disconnect");
                assert!(connect
                    .at_native_policy_generation("tail", generation, || {
                        connect.devservers.set(
                            "tail".into(),
                            devserver::direct_conn(address, "new").unwrap(),
                        )
                    })
                    .is_some());
                connect.finish_devserver_connect("tail", &attempt);
            }));
        });
        cleanup.await;

        assert!(
            DISCONNECT_CLEANUP_PROBE.with(|probe| probe.borrow().is_none()),
            "the cleanup got past its check"
        );
        assert_eq!(
            state.devservers.get("tail").map(|conn| conn.token),
            Some("new".to_string()),
            "the deferred cleanup retired the connection committed after its check"
        );
    }

    /// The page generation `"main"` shows now: what the delivery script of
    /// the page showing now carries.
    fn current_page(state: &AppState) -> u64 {
        state.committed_gen()
    }

    fn test_state() -> (tempfile::TempDir, Arc<AppState>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        (dir, Arc::new(AppState::with_store(store)))
    }

    #[test]
    fn foreground_resume_releases_only_its_own_suspension() {
        let (_dir, state) = test_state();
        assert!(ForegroundResume::reserve(&state, 0).is_none());
        state.suspend_epoch.store(1, Ordering::Release);
        let first = ForegroundResume::reserve(&state, 1).unwrap();
        assert!(ForegroundResume::reserve(&state, 1).is_none());
        state.suspend_epoch.store(3, Ordering::Release);
        let current = ForegroundResume::reserve(&state, 3).unwrap();
        drop(first);
        assert!(ForegroundResume::reserve(&state, 1).is_none());
        assert_eq!(*state.foreground_resume_epoch.lock().unwrap(), Some(3));
        let unpolled = async move {
            let _reservation = current;
        };
        drop(unpolled);
        assert!(ForegroundResume::reserve(&state, 3).is_some());
        assert_eq!(*state.foreground_resume_epoch.lock().unwrap(), None);
    }

    #[tokio::test]
    async fn main_is_launcher_uses_recorded_url_without_reading_webview() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        assert!(main_is_launcher(app.handle())
            .unwrap_err()
            .contains("URL is unavailable"));
        state.set_committed_url_for_test(Some(home.clone()));
        assert_eq!(main_is_launcher(app.handle()), Ok(true));
        main.navigate("https://example.com/notes".parse().unwrap())
            .unwrap();
        assert_eq!(
            main_is_launcher(app.handle()),
            Ok(true),
            "a WebView URL read would see a navigation absent from recorded state"
        );
        state.set_committed_url_for_test(Some("https://example.com/notes".parse().unwrap()));
        assert_eq!(main_is_launcher(app.handle()), Ok(false));

        let no_window = runtime_capability::tests::mock_mobile_app();
        no_window.manage(Arc::clone(&state));
        assert!(main_is_launcher(no_window.handle())
            .unwrap_err()
            .contains("main WebView"));
        let no_state = runtime_capability::tests::mock_mobile_app();
        assert!(main_is_launcher(no_state.handle())
            .unwrap_err()
            .contains("state"));
    }

    /// The platform's URL checks answer no until boot hands out the app
    /// handle they reach the app's state through.
    #[test]
    fn the_platform_url_checks_say_no_before_the_app_exists() {
        assert!(mobile_auth::mobile_app_handle().is_none());
        assert!(!main_url_allowed("about:blank"));
        assert!(!main_is_home(computers_unavailable_url().as_str()));
    }

    #[tokio::test]
    async fn finished_main_page_load_records_its_url() {
        let (_dir, state) = test_state();
        let library_home = tempfile::tempdir().unwrap();
        let embedded = embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(library_home.path().join("library.toml")).unwrap(),
        )
        .await;
        let _ = state.embedded.set(embedded);
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let remote: url::Url = "https://example.com/notes".parse().unwrap();
        state.devservers.set(
            "remote".into(),
            devserver::direct_conn("https://example.com", "tok").unwrap(),
        );
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        let other = runtime_capability::tests::window_at(&app, "other", home.as_str());

        on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Started,
            &remote,
        );
        assert_eq!(current_page(&state), 1, "a load's start retires the page");
        on_main_page_load(
            other.as_ref(),
            tauri::webview::PageLoadEvent::Started,
            &remote,
        );
        on_main_page_load(
            other.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &remote,
        );
        assert_eq!(state.committed_url(), Some(remote.clone()));
        assert_eq!(current_page(&state), 1, "another webview is not main");
        on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &remote,
        );
        assert_eq!(state.committed_url(), Some(remote));
        assert_eq!(current_page(&state), 1);
        assert!(
            state.delivery_evals.lock().unwrap().is_empty(),
            "only the launcher gets the delivery script"
        );
        on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &home,
        );
        assert_eq!(*state.delivery_evals.lock().unwrap(), vec![1]);
    }

    /// Each native navigation of `"main"` retires the page it replaces as it
    /// is dispatched, before the next page's load starts.
    #[tokio::test]
    async fn every_native_navigation_of_main_retires_its_page() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let remote: url::Url = "https://example.com/notes".parse().unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", remote.as_str());

        reload_window_impl(&main, &state).await.unwrap();
        assert_eq!(current_page(&state), 1, "a reload");
        mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
        assert_eq!(current_page(&state), 2, "the way back to Computers");
        state.listeners_proved.store(false, Ordering::Release);
        show_computers_unavailable(&main, &state);
        assert!(state.is_computers_error_page());
        assert!(state.committed_url() == Some(computers_unavailable_url()));
        assert_eq!(current_page(&state), 3, "the Computers error page");
        state.listeners_proved.store(true, Ordering::Release);
        let conn = devserver::DevserverConn {
            https: true,
            host: "example.com".into(),
            port: 443,
            token: String::new(),
            name: "remote".into(),
            gateway: None,
        };
        state.devservers.set("gw:remote".into(), conn.clone());
        wireguard::navigate(
            app.handle(),
            &state,
            "gw:remote",
            &conn,
            main.clone(),
            remote,
            None,
        )
        .await
        .unwrap();
        assert_eq!(current_page(&state), 4, "a remote page");
    }

    #[tokio::test]
    async fn launcher_navigation_records_home_after_a_remote_page() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let remote: url::Url = "https://example.com/notes".parse().unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", remote.as_str());
        state.set_committed_url_for_test(Some(remote));

        mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
        assert_eq!(main.url().unwrap(), home);
        assert_eq!(state.committed_url(), Some(home));
    }

    #[tokio::test]
    async fn wireguard_navigation_records_its_remote_target() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let remote: url::Url = "https://example.com/notes".parse().unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        state.set_committed_url_for_test(Some(home.clone()));
        let conn = devserver::DevserverConn {
            https: true,
            host: "example.com".into(),
            port: 443,
            token: String::new(),
            name: "remote".into(),
            gateway: None,
        };
        state.devservers.set("gw:remote".into(), conn.clone());

        wireguard::navigate(
            app.handle(),
            &state,
            "gw:remote",
            &conn,
            main.clone(),
            remote.clone(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(main.url().unwrap(), remote);
        assert_eq!(state.committed_url(), Some(remote.clone()));

        let generation = state.native_policy_generation("gw:remote");
        let navigation_epoch = state.navigation_epoch();
        state.listeners_proved.store(true, Ordering::Release);
        mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
        assert!(wireguard::navigate_guarded(
            app.handle(),
            &state,
            "gw:remote",
            &conn,
            main.clone(),
            remote.clone(),
            wireguard::NavigationFence {
                operation_epoch: None,
                reconnect: Some((generation, navigation_epoch)),
                opened: None,
                claim: state::NavigationClaim::Force,
                prepared_commit: None,
                departure_tx: None,
            },
        )
        .await
        .is_err());
        assert_eq!(main.url().unwrap(), home);

        let navigation_epoch = state.navigation_epoch();
        state.bump_native_policy_generation("gw:remote");
        assert!(wireguard::navigate_guarded(
            app.handle(),
            &state,
            "gw:remote",
            &conn,
            main.clone(),
            remote,
            wireguard::NavigationFence {
                operation_epoch: None,
                reconnect: Some((generation, navigation_epoch)),
                opened: None,
                claim: state::NavigationClaim::Force,
                prepared_commit: None,
                departure_tx: None,
            },
        )
        .await
        .is_err());
        assert_eq!(main.url().unwrap(), home);
    }

    #[tokio::test]
    async fn back_to_computers_uses_recorded_state_when_webview_disagrees() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let remote: url::Url = "https://example.com/notes".parse().unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());

        state.set_committed_url_for_test(Some(remote.clone()));
        back_to_computers(app.handle());
        assert_eq!(state.committed_url(), Some(home.clone()));
        main.navigate(remote.clone()).unwrap();
        back_to_computers(app.handle());
        assert_eq!(main.url().unwrap(), remote);
        assert_eq!(state.committed_url(), Some(home));
    }

    #[tokio::test]
    async fn back_to_computers_parks_without_listener_proof() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let remote: url::Url = "https://example.com/notes".parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote.as_str());
        state.set_committed_url_for_test(Some(remote));
        let epoch_before = state.navigation_epoch();

        back_to_computers(app.handle());

        assert_eq!(main.url().unwrap().scheme(), "data");
        assert!(state.navigation_epoch() > epoch_before);
        state.cancel_listener_recovery();
    }

    #[tokio::test]
    async fn shared_rostered_policy_requires_exact_persisted_trust() {
        let (_dir, state) = test_state();
        let gateway_id = "gw-feedface";
        let owner = "bob";
        let devserver_id = "d".repeat(64);
        let synth_id = gateway::synthesized_row_id(gateway_id, owner, &devserver_id);
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways.push(config::Gateway {
                id: gateway_id.into(),
                url: "https://id.example.test".into(),
                label: String::new(),
                enabled: true,
                added_at: 0,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_key_file: None,
                wireguard_pending_enrollment: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_protection: Default::default(),
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        let discovery = devserver::GatewayDiscovery {
            kind: "chan-gateway".into(),
            api_version: 1,
            identity_origin: "https://id.example.test".into(),
            mobile_authorize_url: "https://id.example.test/mobile/authorize".into(),
            mobile_entry_url: "https://id.example.test/mobile/v1/devserver/entry".into(),
            mobile_roster_url: "https://id.example.test/mobile/v1/devservers".into(),
            devserver_proxy_origin: "https://devserver.example.test".into(),
            devserver_proxy_host_depth: 2,
            wireguard: None,
        };
        state.gateway_manager.seed_test_runtime(
            gateway_id,
            discovery.clone(),
            vec![gateway::RosterDevserver {
                owner_user_id: uuid::Uuid::from_u128(2),
                owner: owner.into(),
                devserver_id: devserver_id.clone(),
                label: "shared".into(),
                online: true,
                shared: true,
                proxy_origin: Some("https://bob--dddddddddddd.p1.devserver.example.test".into()),
            }],
        );

        let app = tauri::test::mock_app();
        assert_eq!(
            rostered_conn(
                app.handle(),
                &state,
                &synth_id,
                gateway_id,
                owner,
                &devserver_id
            )
            .await
            .unwrap_err(),
            NATIVE_TRUST_REQUIRED
        );

        config::set_native_trust(
            &state.store,
            gateway_id,
            uuid::Uuid::from_u128(3),
            "someone-else",
            &devserver_id,
            true,
        )
        .unwrap();
        assert_eq!(
            require_rostered_native_policy(&state, gateway_id, owner, &devserver_id).unwrap_err(),
            NATIVE_TRUST_REQUIRED,
            "trust for another owner must not widen the grant"
        );

        config::set_native_trust(
            &state.store,
            gateway_id,
            uuid::Uuid::from_u128(2),
            owner,
            &devserver_id,
            true,
        )
        .unwrap();
        assert!(require_rostered_native_policy_generation(
            &state,
            &synth_id,
            gateway_id,
            owner,
            &devserver_id,
            0
        )
        .is_ok());
        state.bump_native_policy_generation(&synth_id);
        assert!(
            require_rostered_native_policy_generation(
                &state,
                &synth_id,
                gateway_id,
                owner,
                &devserver_id,
                0
            )
            .unwrap_err()
            .contains("changed while connecting"),
            "bumped generation aborts an in-flight connect seam"
        );

        state
            .gateway_manager
            .seed_test_runtime(gateway_id, discovery, Vec::new());
        assert!(
            require_rostered_native_policy(&state, gateway_id, owner, &devserver_id)
                .unwrap_err()
                .contains("roster no longer contains"),
            "persisted trust must not outlive authenticated roster membership"
        );
    }

    #[tokio::test]
    async fn rostered_unauthorized_returns_before_its_row_policy_lock_is_released() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let stub = axum::Router::new().route(
            "/mobile/v1/devserver/entry",
            axum::routing::post(|| async { axum::http::StatusCode::UNAUTHORIZED }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, stub).await.unwrap();
        });
        let (_dir, state) = test_state();
        let gateway_id = "gw-feedface";
        let devserver_id = "d".repeat(64);
        let id = gateway::synthesized_row_id(gateway_id, "alice", &devserver_id);
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways.push(config::Gateway {
                id: gateway_id.into(),
                url: origin.clone(),
                label: String::new(),
                enabled: true,
                added_at: 0,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_key_file: None,
                wireguard_pending_enrollment: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_protection: Default::default(),
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: origin.clone(),
                mobile_authorize_url: format!("{origin}/mobile/authorize"),
                mobile_entry_url: format!("{origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{origin}/mobile/v1/devservers"),
                devserver_proxy_origin: "https://proxy.chan.app".into(),
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![gateway::RosterDevserver {
                owner_user_id: uuid::Uuid::from_u128(1),
                owner: "alice".into(),
                devserver_id: devserver_id.clone(),
                label: String::new(),
                online: true,
                shared: false,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            origin.clone(),
            auth::StoredPat {
                id: "test-pat".into(),
                secret: "test-only".into(),
                label: "test".into(),
                expires_at: String::new(),
            },
        );
        let app = tauri::test::mock_app();
        let lock = state.native_policy_lock(&id);
        let guard = lock.lock().await;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            rostered_conn(
                app.handle(),
                &state,
                &id,
                gateway_id,
                "alice",
                &devserver_id,
            ),
        )
        .await;
        if result.is_err() {
            drop(guard);
            server.abort();
            auth::test_gateway_pats().lock().unwrap().remove(&origin);
            panic!("rostered 401 must return while its caller holds the row policy lock");
        }
        let message = result.unwrap().expect_err("401 refuses the row connect");
        assert!(message.contains("sign-in is no longer valid"), "{message}");
        // The cascade removes the gateway runtime before it signals the rows,
        // so the removal is the witness. A Rust listener is not one: Tauri
        // queues an emit that meets another thread's emit until a later emit
        // finds a Rust handler, and nothing else here would deliver it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while state.gateway_manager.view(gateway_id).is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "401 must start the gateway cascade before the row lock is released"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        drop(guard);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            gateway::cascade_disconnect(
                app.handle(),
                &state,
                gateway_id,
                gateway::CascadeReason::Unauthorized,
            ),
        )
        .await
        .expect("the cascade completes after the row lock is released");
        assert!(!auth::test_gateway_pats()
            .lock()
            .unwrap()
            .contains_key(&origin));
        server.abort();
    }

    #[tokio::test]
    async fn offline_rostered_row_notices_and_fails_the_connect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let stub = axum::Router::new().route(
            "/mobile/v1/devserver/entry",
            axum::routing::post(|| async {
                axum::http::Response::builder()
                    .status(404)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        r#"{"error":"not found","reason":"devserver_offline","label":"lap"}"#,
                    ))
                    .unwrap()
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, stub).await.unwrap();
        });

        let ds64 = "d".repeat(64);
        let (_dir, state) = test_state();
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways.push(config::Gateway {
                id: "gw-feedface".into(),
                url: origin.clone(),
                label: String::new(),
                enabled: true,
                added_at: 0,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_key_file: None,
                wireguard_pending_enrollment: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_protection: Default::default(),
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        state.gateway_manager.seed_test_runtime(
            "gw-feedface",
            devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: origin.clone(),
                mobile_authorize_url: format!("{origin}/mobile/authorize"),
                mobile_entry_url: format!("{origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{origin}/mobile/v1/devservers"),
                devserver_proxy_origin: "https://proxy.chan.app".into(),
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![gateway::RosterDevserver {
                owner_user_id: uuid::Uuid::from_u128(1),
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: String::new(),
                online: false,
                shared: false,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            origin.clone(),
            auth::StoredPat {
                id: "pat-1".into(),
                secret: "s3cret".into(),
                label: "test".into(),
                expires_at: String::new(),
            },
        );
        let app = tauri::test::mock_app();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        app.listen(gateway::LAUNCHER_NOTICE, move |event| {
            let _ = tx.send(event.payload().to_string());
        });

        let message = rostered_conn(
            app.handle(),
            &state,
            &format!("gw:feedface:alice:{ds64}"),
            "gw-feedface",
            "alice",
            &ds64,
        )
        .await
        .expect_err("offline entry fails the connect");
        assert!(message.contains("not currently connected"), "{message}");
        let payload = rx.try_recv().expect("offline notice emitted");
        let notice: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(notice["kind"], "info");
        assert_eq!(notice["source"]["type"], "devserver");

        auth::test_gateway_pats().lock().unwrap().remove(&origin);
        server.abort();
    }

    #[tokio::test]
    async fn rostered_conn_happy_path_builds_gateway_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let identity_origin = format!("http://{addr}");
        let proxy_apex = format!("http://localtest.me:{}", addr.port());
        let proxy_origin = format!("http://alice--aaaaaaaaaaaa.p1.localtest.me:{}", addr.port());
        let response_proxy = proxy_origin.clone();
        let owner_user_id = uuid::Uuid::from_u128(7);
        let ds64 = "a".repeat(64);
        let ds64_route = ds64.clone();

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post(move || {
                    let proxy_origin = response_proxy.clone();
                    let ds64 = ds64_route.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "owner_user_id": owner_user_id,
                            "username": "alice",
                            "devserver_id": ds64,
                            "proxy_origin": proxy_origin,
                            "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                            "entry_credential": "entry-cred-1",
                        }))
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=opaque-gate; Path=/; HttpOnly",
                        )
                        .header("set-cookie", "__Host-devserver_csrf=csrf-tok; Path=/")
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let (_dir, state) = test_state();
        let gateway_id = "gw-happy";
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways.push(config::Gateway {
                id: gateway_id.into(),
                url: identity_origin.clone(),
                label: "Prod Gateway".into(),
                enabled: true,
                added_at: 0,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_key_file: None,
                wireguard_pending_enrollment: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_protection: Default::default(),
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: identity_origin.clone(),
                mobile_authorize_url: format!("{identity_origin}/mobile/authorize"),
                mobile_entry_url: format!("{identity_origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{identity_origin}/mobile/v1/devservers"),
                devserver_proxy_origin: proxy_apex,
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![gateway::RosterDevserver {
                owner_user_id,
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "workstation".into(),
                online: true,
                shared: false,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-happy".into(),
                secret: "secret-happy".into(),
                label: "happy".into(),
                expires_at: String::new(),
            },
        );

        let app = tauri::test::mock_app();
        let synth_id = gateway::synthesized_row_id(gateway_id, "alice", &ds64);
        let conn = rostered_conn(app.handle(), &state, &synth_id, gateway_id, "alice", &ds64)
            .await
            .expect("happy-path rostered connect builds DevserverConn");
        assert_eq!(conn.name, "workstation");
        assert_eq!(conn.port, addr.port());
        assert_eq!(conn.gateway.as_ref().unwrap().proxy_origin, proxy_origin);

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn workspace_lifecycle_helpers_and_disconnected_refusals() {
        assert_eq!(devserver_route_prefix("notes-1a2b"), "/notes-1a2b");
        assert_eq!(devserver_route_prefix("/notes-1a2b"), "/notes-1a2b");

        let mapped = to_launcher_workspace(
            "gw:1",
            Some("lib-77".into()),
            devserver::DevserverWorkspaceRow {
                prefix: "/notes-1a2b".into(),
                path: "/srv/notes".into(),
                label: "notes".into(),
                on: true,
                status: chan_server::WorkspaceStatus::Running,
                error: None,
                url: "https://alice--disc.proxy.example/notes-1a2b/index.html".into(),
            },
        );
        assert_eq!(mapped.workspace_id, "notes-1a2b");
        assert_eq!(mapped.prefix, "notes-1a2b");
        assert_eq!(mapped.devserver_id.as_deref(), Some("gw:1"));
        assert_eq!(mapped.library_id.as_deref(), Some("lib-77"));

        let (_dir, state) = test_state();
        assert!(set_devserver_workspace_on_impl(
            &state,
            "gw:1".into(),
            "notes".into(),
            true,
            false
        )
        .await
        .unwrap_err()
        .contains("not connected"));
        assert!(
            forget_devserver_workspace_impl(&state, "gw:1".into(), "notes".into(), false)
                .await
                .unwrap_err()
                .contains("not connected")
        );
    }

    #[tokio::test]
    async fn set_and_forget_devserver_workspace_impl_map_outcomes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = axum::Router::new()
            .route(
                "/api/library/workspaces/notes/on",
                axum::routing::post(|| async {
                    axum::Json(serde_json::json!({
                        "workspace_id": "notes",
                        "path": "/srv/notes",
                        "status": "running",
                        "error": null,
                        "label": "notes",
                        "on": true,
                        "library_id": "lib-1",
                        "devserver_id": null,
                        "prefix": "notes",
                    }))
                }),
            )
            .route(
                "/api/library/workspaces/notes/off",
                axum::routing::post(
                    |axum::Json(body): axum::Json<serde_json::Value>| async move {
                        if body.get("force").and_then(|v| v.as_bool()) == Some(true) {
                            axum::http::Response::builder()
                                .status(axum::http::StatusCode::NO_CONTENT)
                                .body(axum::body::Body::empty())
                                .unwrap()
                        } else {
                            axum::http::Response::builder()
                                .status(axum::http::StatusCode::CONFLICT)
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(
                                    r#"{"error":"live_terminals","active_terminals":2}"#,
                                ))
                                .unwrap()
                        }
                    },
                ),
            )
            .route(
                "/api/library/workspaces/notes",
                axum::routing::delete(|| async { axum::http::StatusCode::NO_CONTENT }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async { axum::Json(Vec::<serde_json::Value>::new()) }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let (_dir, state) = test_state();
        let gw = devserver::GatewayConn::new(
            format!("http://{addr}"),
            format!("http://{addr}/mobile/v1/devserver/entry"),
            format!("http://{addr}"),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-ws");
        state.devservers.set(
            "gw:1".into(),
            devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: String::new(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );
        state
            .devserver_feed
            .seed_library_id("gw:1".into(), "lib-1".into());

        let on_outcome =
            set_devserver_workspace_on_impl(&state, "gw:1".into(), "notes".into(), true, false)
                .await
                .unwrap();
        let chan_server::SetWorkspaceOnOutcome::Done { workspace } = on_outcome else {
            panic!("expected Done on mount");
        };
        let ws = workspace.expect("turn-on returns workspace row");
        assert_eq!(ws.prefix, "notes");
        assert_eq!(ws.devserver_id.as_deref(), Some("gw:1"));
        assert_eq!(ws.library_id.as_deref(), Some("lib-1"));

        let unforced_off =
            set_devserver_workspace_on_impl(&state, "gw:1".into(), "notes".into(), false, false)
                .await
                .unwrap();
        assert!(matches!(
            unforced_off,
            chan_server::SetWorkspaceOnOutcome::NeedsForce {
                active_terminals: 2
            }
        ));

        let forced_off =
            set_devserver_workspace_on_impl(&state, "gw:1".into(), "notes".into(), false, true)
                .await
                .unwrap();
        assert!(matches!(
            forced_off,
            chan_server::SetWorkspaceOnOutcome::Done { workspace: None }
        ));

        let forgotten =
            forget_devserver_workspace_impl(&state, "gw:1".into(), "notes".into(), true)
                .await
                .unwrap();
        assert!(matches!(
            forgotten,
            chan_server::SetWorkspaceOnOutcome::Done { workspace: None }
        ));

        server.abort();
    }

    fn sample_remote_record(
        library_id: &str,
        window_id: &str,
        kind: chan_server::WindowKind,
    ) -> chan_server::WindowRecord {
        chan_server::WindowRecord {
            window_id: window_id.into(),
            library_id: library_id.into(),
            kind,
            title: "Test".into(),
            ordinal: 1,
            label: "Test".into(),
            workspace_path: Some("/srv/notes".into()),
            prefix: "/notes".into(),
            token: "tok".into(),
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

    #[tokio::test]
    async fn workspace_poll_does_not_replace_a_feed_opened_during_fetch() {
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let release_handler = Arc::clone(&release);
        let live_tmux = chan_server::TmuxConnectionRecord {
            connection: "term/live".into(),
            library_id: "lib-live".into(),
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
            control_window: "w-live".into(),
        };
        let mut stale_tmux = live_tmux.clone();
        stale_tmux.connection = "term/stale".into();
        let router = axum::Router::new()
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(move || {
                    let release = Arc::clone(&release_handler);
                    let entered = entered_tx.clone();
                    async move {
                        let _ = entered.send(());
                        release.notified().await;
                        axum::Json(vec![sample_remote_record(
                            "lib-stale",
                            "w-stale",
                            chan_server::WindowKind::Workspace,
                        )])
                    }
                }),
            )
            .route(
                "/api/library/tmux",
                axum::routing::get(move || {
                    let rows = vec![stale_tmux.clone()];
                    async move { axum::Json(rows) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gateway = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin,
            "pat-poll".into(),
        );
        gateway.seed_fresh_session_for_test("csrf-poll");
        let conn = devserver::DevserverConn {
            https: false,
            host: "127.0.0.1".into(),
            port: addr.port(),
            token: String::new(),
            name: "poll-box".into(),
            gateway: Some(Box::new(gateway)),
        };
        let id = "gw:poll-race".to_string();
        state.devservers.set(id.clone(), conn.clone());
        let snapshot = Arc::new(Mutex::new(state::DevserverWindowSnapshot::default()));
        state
            .devserver_feed
            .register_windows(id.clone(), Arc::clone(&snapshot));
        let cancel = state.replace_devserver_cancel(&id);
        spawn_devserver_poll(
            Arc::clone(&state),
            id,
            conn,
            Arc::clone(&snapshot),
            Vec::new(),
            cancel.clone(),
        );
        state.devserver_poll_resync.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(2), entered_rx.recv())
            .await
            .expect("workspace poll reached the window fetch")
            .expect("window fetch signal");
        {
            let mut snap = snapshot.lock().unwrap();
            snap.feed_open = true;
            snap.windows = vec![sample_remote_record(
                "lib-live",
                "w-live",
                chan_server::WindowKind::Workspace,
            )];
            snap.tmux_connections = vec![live_tmux];
        }
        let processed = state.devserver_poll_processed.notified();
        tokio::pin!(processed);
        processed.as_mut().enable();
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(2), processed)
            .await
            .expect("workspace poll processed both stale responses");
        assert_eq!(snapshot.lock().unwrap().windows[0].window_id, "w-live");
        assert_eq!(
            snapshot.lock().unwrap().tmux_connections[0].connection,
            "term/live"
        );
        cancel.cancel();
        server.abort();
    }

    async fn install_test_embedded(
        state: &AppState,
    ) -> (tempfile::TempDir, Arc<tokio::sync::Notify>) {
        let lib_home = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(lib_home.path().join("library.toml"))
            .expect("open library");
        let embedded = crate::embedded::EmbeddedServer::for_tests(library).await;
        let notify = embedded.library_change_notify();
        embedded.install_devserver_feed(
            Arc::clone(&state.devserver_feed) as Arc<dyn chan_server::DevserverFeedSource>
        );
        let _ = state.embedded.set(embedded);
        (lib_home, notify)
    }

    fn query_map(url: &url::Url) -> std::collections::HashMap<String, String> {
        url.query_pairs().into_owned().collect()
    }

    #[tokio::test]
    async fn refresh_devserver_windows_updates_feed_and_signals_library_change() {
        use chan_server::DevserverFeedSource;

        let windows_store = Arc::new(Mutex::new(vec![sample_remote_record(
            "lib-1",
            "w-1",
            chan_server::WindowKind::Workspace,
        )]));
        let ws_get = Arc::clone(&windows_store);
        let router = axum::Router::new().route(
            "/api/library/windows",
            axum::routing::get(move || {
                let ws = Arc::clone(&ws_get);
                async move { axum::Json(ws.lock().unwrap().clone()) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let (_lib_home, notify) = install_test_embedded(&state).await;
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin,
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-ref");
        let conn = devserver::DevserverConn {
            https: false,
            host: "127.0.0.1".into(),
            port: addr.port(),
            token: String::new(),
            name: "box".into(),
            gateway: Some(Box::new(gw)),
        };
        state.devservers.set("gw:1".into(), conn.clone());
        state.devserver_feed.register_windows(
            "gw:1".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::default())),
        );
        state.devserver_feed.set_down("gw:1", true);

        let notified = notify.notified();
        refresh_devserver_windows(&state, "gw:1", &conn)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .expect("first refresh clears down and notifies");
        assert_eq!(state.devserver_feed.windows().len(), 1);

        // Repeat with unchanged response must not fire a spurious change signal.
        refresh_devserver_windows(&state, "gw:1", &conn)
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(80), notify.notified())
                .await
                .is_err(),
            "unchanged snapshot should not re-signal"
        );

        server.abort();
    }

    #[tokio::test]
    async fn refresh_and_connect_fetch_library_tmux_into_devserver_feed() {
        use chan_server::DevserverFeedSource;

        let tmux_record = chan_server::TmuxConnectionRecord {
            connection: "term/one".into(),
            library_id: "lib-tmux".into(),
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
        let tmux_store = Arc::new(Mutex::new(vec![tmux_record.clone()]));
        let tmux_get = Arc::clone(&tmux_store);
        let ds64 = "c".repeat(64);
        let owner_user_id = uuid::Uuid::from_u128(9);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let proxy_origin = format!("http://alice--cccccccccccc.p1.localtest.me:{}", addr.port());
        let proxy_for_entry = proxy_origin.clone();
        let ds64_entry = ds64.clone();

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post(move || {
                    let ds64 = ds64_entry.clone();
                    let proxy_origin = proxy_for_entry.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "owner_user_id": owner_user_id,
                            "username": "alice",
                            "devserver_id": ds64,
                            "proxy_origin": proxy_origin,
                            "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                            "entry_credential": "cred-tmux",
                        }))
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-tmux; Path=/; HttpOnly; Max-Age=120",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-tmux; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(|| async { axum::Json(Vec::<chan_server::WindowRecord>::new()) }),
            )
            .route(
                "/api/library/tmux",
                axum::routing::get(move || {
                    let store = Arc::clone(&tmux_get);
                    async move { axum::Json(store.lock().unwrap().clone()) }
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "color": "#3b82f6" })) }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let (_lib_home, notify) = install_test_embedded(&state).await;
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin,
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-tmux");
        let conn = devserver::DevserverConn {
            https: false,
            host: "127.0.0.1".into(),
            port: addr.port(),
            token: String::new(),
            name: "box".into(),
            gateway: Some(Box::new(gw)),
        };
        state.devservers.set("gw:tmux".into(), conn.clone());
        state.devserver_feed.register_windows(
            "gw:tmux".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::default())),
        );

        let notified = notify.notified();
        refresh_devserver_windows(&state, "gw:tmux", &conn)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .expect("tmux refresh signals library change");
        assert_eq!(
            state.devserver_feed.tmux_connections(),
            vec![tmux_record.clone()]
        );
        assert_eq!(
            state.devserver_feed.library_id_of("gw:tmux").as_deref(),
            Some("lib-tmux")
        );

        // connect_rostered_devserver_inner also seeds tmux_connections on initial connect.
        let gateway_id = "gw-tmux2";
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways.push(config::Gateway {
                id: gateway_id.into(),
                url: format!("http://127.0.0.1:{}", addr.port()),
                label: "Gateway".into(),
                enabled: true,
                added_at: 0,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_key_file: None,
                wireguard_pending_enrollment: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_protection: Default::default(),
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        let local_origin = format!("http://127.0.0.1:{}", addr.port());
        let proxy_apex = format!("http://localtest.me:{}", addr.port());
        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: local_origin.clone(),
                mobile_authorize_url: format!("{local_origin}/mobile/authorize"),
                mobile_entry_url: format!("{local_origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{local_origin}/mobile/v1/devservers"),
                devserver_proxy_origin: proxy_apex,
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![gateway::RosterDevserver {
                owner_user_id,
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "box".into(),
                online: true,
                shared: false,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            local_origin.clone(),
            auth::StoredPat {
                id: "pat-tmux".into(),
                secret: "secret-tmux".into(),
                label: "tmux".into(),
                expires_at: String::new(),
            },
        );
        let app = runtime_capability::tests::mock_mobile_app();
        let synth_id = gateway::synthesized_row_id(gateway_id, "alice", &ds64);
        connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
            .await
            .expect("connect_devserver populates tmux_connections");
        assert!(state
            .devserver_feed
            .tmux_connections()
            .contains(&tmux_record));
        assert_eq!(
            state.devserver_feed.library_id_of(&synth_id).as_deref(),
            Some("lib-tmux")
        );

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&local_origin);
        server.abort();
    }

    #[test]
    fn native_vocabulary_returns_version_build_and_gateway_commands() {
        let app = tauri::test::mock_app();
        let vocab = native_vocabulary_for(app.handle());
        assert_eq!(vocab.version, app.package_info().version.to_string());
        assert_eq!(vocab.build, CHAN_IOS_BUILD_ID);
        let expected: Vec<String> = runtime_capability::GATEWAY_WINDOW_COMMANDS
            .iter()
            .map(|c| (*c).to_string())
            .collect();
        assert_eq!(vocab.commands, expected);
    }

    #[test]
    fn native_vocabulary_runs_as_an_async_command() {
        fn require_future<F: std::future::Future<Output = NativeVocabulary>>(
            _: impl Fn(tauri::AppHandle, tauri::WebviewWindow, Option<u32>, Option<u32>) -> F,
        ) {
        }
        require_future(native_vocabulary);
    }

    #[tokio::test]
    async fn focus_library_window_validates_unhides_and_avoids_reloading_same_window() {
        let windows_store = Arc::new(Mutex::new(vec![
            {
                let mut r =
                    sample_remote_record("lib-1", "w-1", chan_server::WindowKind::Workspace);
                r.hidden = true;
                r
            },
            {
                let mut r = sample_remote_record("lib-1", "w-2", chan_server::WindowKind::Terminal);
                r.prefix = "/terminal".into();
                r.hidden = true;
                r
            },
        ]));
        let vis_hits = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
        let ws_get = Arc::clone(&windows_store);
        let ws_post = Arc::clone(&windows_store);
        let vis_r = Arc::clone(&vis_hits);

        let router = axum::Router::new()
            .route(
                "/api/library/windows",
                axum::routing::get(move || {
                    let ws = Arc::clone(&ws_get);
                    async move { axum::Json(ws.lock().unwrap().clone()) }
                }),
            )
            .route(
                "/api/library/windows/{id}/visibility",
                axum::routing::post(
                    move |axum::extract::Path(id): axum::extract::Path<String>,
                          axum::Json(body): axum::Json<serde_json::Value>| {
                        let ws = Arc::clone(&ws_post);
                        let vis = Arc::clone(&vis_r);
                        async move {
                            let hidden = body["hidden"].as_bool().unwrap_or(false);
                            vis.lock().unwrap().push((id.clone(), hidden));
                            if let Some(row) =
                                ws.lock().unwrap().iter_mut().find(|r| r.window_id == id)
                            {
                                row.hidden = hidden;
                            }
                            axum::http::StatusCode::NO_CONTENT
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-focus");
        state.devservers.set(
            "gw:1".into(),
            devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: String::new(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );
        state.devserver_feed.register_windows(
            "gw:1".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(
                windows_store.lock().unwrap().clone(),
            ))),
        );

        let app = tauri::test::mock_app();
        let start_url = format!("{origin}/notes/index.html?w=w-1&lib=lib-1");
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(start_url.parse().unwrap()),
        )
        .build()
        .unwrap();

        // Reject invalid window ids.
        assert!(
            focus_library_window_impl(app.handle(), &state, &main, String::new())
                .await
                .is_err()
        );
        assert!(
            focus_library_window_impl(app.handle(), &state, &main, "lib-1::w-2".into())
                .await
                .is_err()
        );

        // Focusing already-open w-1 unhides without reloading URL.
        focus_library_window_impl(app.handle(), &state, &main, "w-1".into())
            .await
            .unwrap();
        assert_eq!(main.url().unwrap().as_str(), start_url);
        assert_eq!(vis_hits.lock().unwrap().as_slice(), [("w-1".into(), false)]);
        assert!(
            !state
                .devserver_feed
                .record_for_window_id("w-1")
                .unwrap()
                .1
                .hidden
        );

        // Focusing w-2 unhides and navigates main to w-2.
        focus_library_window_impl(app.handle(), &state, &main, "w-2".into())
            .await
            .unwrap();
        assert_eq!(
            query_map(&main.url().unwrap()).get("w").map(String::as_str),
            Some("w-2")
        );
        assert!(
            !state
                .devserver_feed
                .record_for_window_id("w-2")
                .unwrap()
                .1
                .hidden
        );

        // Loopback origin is rejected.
        let loopback: url::Url = "http://127.0.0.1:8471/?t=boot".parse().unwrap();
        main.navigate(loopback.clone()).unwrap();
        state.set_committed_url_for_test(Some(loopback));
        assert!(
            focus_library_window_impl(app.handle(), &state, &main, "w-1".into())
                .await
                .is_err()
        );

        server.abort();
    }

    #[tokio::test]
    async fn create_library_window_and_open_new_window_handle_tmux_workspace_and_terminal() {
        let minted = Arc::new(Mutex::new(Vec::<chan_server::CreateWindow>::new()));
        let minted_r = Arc::clone(&minted);
        let router = axum::Router::new()
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(vec![chan_server::LauncherWorkspace {
                        workspace_id: "notes-1a2b".into(),
                        path: "/srv/notes".into(),
                        status: chan_server::WorkspaceStatus::Running,
                        error: None,
                        label: "notes".into(),
                        on: true,
                        library_id: Some("lib-1".into()),
                        devserver_id: None,
                        prefix: "notes-1a2b".into(),
                    }])
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::post(
                    move |axum::Json(req): axum::Json<chan_server::CreateWindow>| {
                        let minted = Arc::clone(&minted_r);
                        async move {
                            let idx = {
                                let mut guard = minted.lock().unwrap();
                                guard.push(req.clone());
                                guard.len()
                            };
                            let mut rec =
                                sample_remote_record("lib-1", &format!("w-new-{idx}"), req.kind);
                            rec.workspace_path = req.workspace_path;
                            rec.prefix = if req.kind == chan_server::WindowKind::Workspace {
                                "/notes-1a2b".into()
                            } else {
                                "/terminal".into()
                            };
                            axum::Json(rec)
                        }
                    },
                )
                .get(|| async { axum::Json(Vec::<chan_server::WindowRecord>::new()) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-create");
        state.devservers.set(
            "gw:1".into(),
            devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: String::new(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );
        let mut ws_rec = sample_remote_record("lib-1", "w-ws", chan_server::WindowKind::Workspace);
        ws_rec.workspace_path = Some("/srv/notes".into());
        let mut tmux_rec =
            sample_remote_record("lib-1", "w-tmux", chan_server::WindowKind::Terminal);
        tmux_rec.tmux = Some(chan_server::TmuxWindowMark {
            connection: "c1".into(),
            control: false,
            user_label: false,
        });
        state.devserver_feed.register_windows(
            "gw:1".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                ws_rec, tmux_rec,
            ]))),
        );

        let app = tauri::test::mock_app();
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(
                format!("{origin}/notes-1a2b/index.html?w=w-tmux&lib=lib-1")
                    .parse()
                    .unwrap(),
            ),
        )
        .build()
        .unwrap();

        // Non-control tmux window dispatches app.tmux.newWindow without minting.
        open_new_window_impl(app.handle(), &state, &main)
            .await
            .unwrap();
        assert!(minted.lock().unwrap().is_empty());

        // Workspace window mints another window of the same workspace_path.
        main.navigate(
            format!("{origin}/notes-1a2b/index.html?w=w-ws&lib=lib-1")
                .parse()
                .unwrap(),
        )
        .unwrap();
        open_new_window_impl(app.handle(), &state, &main)
            .await
            .unwrap();
        assert_eq!(minted.lock().unwrap().len(), 1);
        assert_eq!(
            minted.lock().unwrap()[0].kind,
            chan_server::WindowKind::Workspace
        );
        assert_eq!(
            minted.lock().unwrap()[0].workspace_path.as_deref(),
            Some("/srv/notes")
        );
        assert_eq!(
            query_map(&main.url().unwrap()).get("w").map(String::as_str),
            Some("w-new-1")
        );

        // create_library_window resolves workspace_id to /srv/notes and navigates.
        create_library_window_impl(
            app.handle(),
            &state,
            &main,
            chan_server::WindowKind::Workspace,
            Some("notes-1a2b".into()),
        )
        .await
        .unwrap();
        assert_eq!(minted.lock().unwrap().len(), 2);
        assert_eq!(
            query_map(&main.url().unwrap()).get("w").map(String::as_str),
            Some("w-new-2")
        );

        server.abort();
    }

    #[tokio::test]
    async fn toggle_launcher_and_show_computers_and_abandon_and_reconnect_flow() {
        let (_dir, state) = test_state();
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();

        let app = tauri::test::mock_app();
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(home.clone()),
        )
        .build()
        .unwrap();

        // Loopback: toggle_launcher_panel is a no-op; remote-only commands refuse.
        assert_eq!(
            toggle_launcher_panel_impl(&main, &state).await.unwrap(),
            MobileLeaveOutcome::stayed("already_on_launcher")
        );
        assert_eq!(main.url().unwrap(), home);
        assert!(show_computers_for_window_impl(&main, &state).await.is_err());
        abandon_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .expect("abandon returns to Computers even when no devserver is resolved");
        reconnect_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .expect_err("reconnect cannot acknowledge a missing devserver");

        // Navigate to a remote origin with ?lib=lib-1 (simulating a disconnected
        // devserver whose library_ids cache still remembers gw:1).
        state
            .devserver_feed
            .seed_library_id("gw:1".into(), "lib-1".into());
        let remote_url: url::Url =
            "https://alice--aaaa.proxy.example/notes/index.html?w=w-1&lib=lib-1"
                .parse()
                .unwrap();
        main.navigate(remote_url.clone()).unwrap();
        state.set_committed_url_for_test(Some(remote_url.clone()));

        // show_computers_for_window navigates home and queues pending_show_card.
        show_computers_for_window_impl(&main, &state).await.unwrap();
        assert!(same_page(&main.url().unwrap(), &home));
        assert_eq!(
            *state.pending_show_card.lock().unwrap(),
            Some(Some("gw:1".to_string()))
        );

        // Delivery emits launcher-show-devserver-card once and clears the slot.
        let (card_tx, mut card_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        main.listen("launcher-show-devserver-card", move |event| {
            let _ = card_tx.send(event.payload().to_string());
        });
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();
        let payload = card_rx.try_recv().expect("card event emitted");
        let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed["devserverId"], "gw:1");
        assert!(state.pending_show_card.lock().unwrap().is_none());
        // Second call is a no-op.
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();
        assert!(card_rx.try_recv().is_err());

        // toggle_launcher_panel from remote navigates home.
        main.navigate(remote_url.clone()).unwrap();
        state.set_committed_url_for_test(Some(remote_url.clone()));
        assert_eq!(
            toggle_launcher_panel_impl(&main, &state).await.unwrap(),
            MobileLeaveOutcome::Navigated
        );
        assert!(same_page(&main.url().unwrap(), &home));

        // abandon_devserver_for_window tears down, navigates home, and emits devserver-abandon.
        state.devservers.set(
            "gw:1".into(),
            devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: 9999,
                token: String::new(),
                name: "box".into(),
                gateway: None,
            },
        );
        let (teardown_tx, mut teardown_rx) = tokio::sync::mpsc::unbounded_channel();
        *state.teardown_observed_urls.lock().unwrap() = Some(teardown_tx);
        main.navigate(remote_url.clone()).unwrap();
        state.set_committed_url_for_test(Some(remote_url));
        abandon_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .unwrap();
        assert_eq!(settle_abandon(&state).await, "gw:1");
        let teardown_url = teardown_rx
            .try_recv()
            .expect("Abandon teardown must report the current URL")
            .expect("main URL must be readable during teardown");
        assert!(
            same_page(&teardown_url, &home),
            "Abandon must navigate before teardown"
        );
        assert!(!state.devservers.is_connected("gw:1"));
        assert!(same_page(&main.url().unwrap(), &home));
    }

    /// Awaits the teardown the last Abandon spawned and returns the devserver id
    /// it emitted `devserver-abandon` for, once that emit returned. A Rust
    /// listener on the event is no witness here: Tauri parks an emit that meets
    /// another thread's emit on the same app and hands it to Rust listeners
    /// only at a later emit that finds one.
    async fn settle_abandon(state: &AppState) -> String {
        let teardown = state
            .abandon_teardown
            .lock()
            .unwrap()
            .take()
            .expect("Abandon recorded no teardown");
        tokio::time::timeout(std::time::Duration::from_secs(30), teardown)
            .await
            .expect("Abandon teardown still running after 30 s")
            .expect("Abandon teardown task panicked")
            .expect("Abandon's devserver-abandon emit failed")
    }

    /// The launcher's own events go out only while "main" shows a launcher
    /// that proved its listener on the current load: a devserver's page, a
    /// launcher still loading and a launcher being replaced hear none.
    /// A native navigation away from a listening launcher that fails before
    /// it commits (WebKit tells wry nothing) leaves the launcher showing.
    /// Once the WebView reports the launcher's URL again and no load has
    /// started, the launcher is proved again and hears its events. Nothing
    /// is proved while a navigation to another page is pending, after a load
    /// starts, or when the page left was no listening launcher.
    #[tokio::test]
    async fn a_launcher_a_failed_navigation_left_is_proved_again() {
        use std::time::Duration;

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        *state.uncommitted_check_every_for_test.lock().unwrap() = Some(Duration::from_millis(5));
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let devserver: url::Url = "https://alice--aaaa.proxy.example/notes/index.html?w=w-1"
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        state.set_committed_url_for_test(Some(home.clone()));
        let heard = Arc::new(std::sync::Mutex::new(0usize));
        let count = Arc::clone(&heard);
        app.listen(serve::SERVES_CHANGED, move |_| *count.lock().unwrap() += 1);
        let prove = |generation| {
            mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, generation).unwrap()
        };
        let evals = || state.delivery_evals.lock().unwrap().clone();
        let settle = || tokio::time::sleep(Duration::from_millis(60));
        prove(current_page(&state));
        refresh_launcher(app.handle(), &state);
        assert_eq!(*heard.lock().unwrap(), 1, "the listening launcher");

        // Pending: WebKit reports the URL being loaded.
        navigate_main(&main, &state, devserver.clone()).unwrap();
        let left = current_page(&state);
        settle().await;
        assert_eq!(evals(), Vec::<u64>::new(), "no proof while it is pending");
        refresh_launcher(app.handle(), &state);
        assert_eq!(
            *heard.lock().unwrap(),
            1,
            "a launcher being left hears nothing"
        );

        // Failed: WebKit reports the launcher's URL again, no load started.
        main.navigate(home.clone()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while evals().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the launcher was not proved again"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(evals(), vec![left]);
        prove(left);
        refresh_launcher(app.handle(), &state);
        assert_eq!(*heard.lock().unwrap(), 2, "the launcher proved again");

        // Committed: a load started, so nothing is proved.
        state.delivery_evals.lock().unwrap().clear();
        navigate_main(&main, &state, devserver.clone()).unwrap();
        commit_navigation(app.handle(), &state, &devserver, None);
        main.navigate(home.clone()).unwrap();
        settle().await;
        assert_eq!(evals(), Vec::<u64>::new(), "a load started");

        // Left a page that was no listening launcher: nothing is proved.
        main.navigate(devserver.clone()).unwrap();
        commit_navigation(app.handle(), &state, &devserver, None);
        navigate_main(&main, &state, home).unwrap();
        settle().await;
        assert_eq!(evals(), Vec::<u64>::new(), "the page left was no launcher");
    }

    /// A second native navigation dispatched while the first is still pending
    /// (a repeat tap, a reconnect) has left the same launcher, so a failure
    /// before it commits proves that launcher again too.
    #[tokio::test]
    async fn a_second_dispatch_before_the_first_commits_still_proves_the_launcher() {
        use std::time::Duration;

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        *state.uncommitted_check_every_for_test.lock().unwrap() = Some(Duration::from_millis(5));
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let devserver: url::Url = "https://alice--aaaa.proxy.example/notes/index.html?w=w-1"
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        state.set_committed_url_for_test(Some(home.clone()));
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();

        navigate_main(&main, &state, devserver.clone()).unwrap();
        navigate_main(&main, &state, devserver).unwrap();
        let second = current_page(&state);
        main.navigate(home).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while state.delivery_evals.lock().unwrap().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the launcher the first dispatch left was not proved again"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(*state.delivery_evals.lock().unwrap(), vec![second]);
    }

    #[tokio::test]
    async fn launcher_events_reach_only_the_listening_launcher() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let main = runtime_capability::tests::window_at(
            &app,
            "main",
            "https://alice--aaaa.proxy.example/notes/index.html?w=w-1",
        );
        let heard = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        for event in [
            gateway::LAUNCHER_NOTICE,
            serve::SERVES_CHANGED,
            "devserver-abandon",
        ] {
            let heard = Arc::clone(&heard);
            app.listen(event, move |_| heard.lock().unwrap().push(event));
        }
        let emit_each = || {
            gateway::emit_notice(
                app.handle(),
                "error",
                "gateway",
                "gw:1",
                "Work",
                "Gateway",
                "unreachable",
            );
            refresh_launcher(app.handle(), &state);
            emit_devserver_abandon(app.handle(), &state, "gw:1").unwrap();
        };
        emit_each();
        assert_eq!(
            *heard.lock().unwrap(),
            Vec::<&str>::new(),
            "a devserver's page"
        );
        main.navigate(home.clone()).unwrap();
        commit_navigation(app.handle(), &state, &home, None);
        emit_each();
        assert_eq!(
            *heard.lock().unwrap(),
            Vec::<&str>::new(),
            "a loading launcher"
        );
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();
        emit_each();
        assert_eq!(
            *heard.lock().unwrap(),
            vec![
                gateway::LAUNCHER_NOTICE,
                serve::SERVES_CHANGED,
                "devserver-abandon"
            ],
            "the listening launcher"
        );
        heard.lock().unwrap().clear();
        commit_navigation(app.handle(), &state, &home, None);
        emit_each();
        assert_eq!(
            *heard.lock().unwrap(),
            Vec::<&str>::new(),
            "a replaced launcher"
        );
    }

    /// Every emit of the phone apps goes through `emit_to_launcher`, save
    /// the two a devserver's page listens for: the recovery state and the
    /// terminal opacity. A new direct emit fails here until it is placed.
    #[test]
    fn only_the_recovery_state_and_opacity_skip_the_launcher_check() {
        let common = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
        let mut direct = Vec::new();
        for dir in [
            common.to_string(),
            format!("{common}/../../ios/src"),
            format!("{common}/../../android/src"),
        ] {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                let production = ["mod tests {", "pub(crate) mod tests {", "pub mod tests {"]
                    .iter()
                    .fold(text.as_str(), |rest, module| {
                        rest.split(&format!("\n#[cfg(test)]\n{module}"))
                            .next()
                            .unwrap()
                    });
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                for line in production.lines().map(str::trim) {
                    if line.starts_with("//") {
                        continue;
                    }
                    if [
                        "emit(",
                        "emit_to(",
                        "emit_filter(",
                        "emit_str(",
                        "emit_str_to(",
                        "emit_str_filter(",
                    ]
                    .iter()
                    .any(|call| {
                        line.contains(&format!(".{call}")) || line.contains(&format!("::{call}"))
                    }) {
                        direct.push(format!("{name}: {line}"));
                    }
                }
            }
        }
        direct.sort();
        assert_eq!(
            direct,
            vec![
                "lib.rs: tauri::Emitter::emit(app, event, payload)",
                "mobile_auth.rs: tauri::Emitter::emit(app, \"mobile-recovery-state\", payload)",
                "terminal_opacity.rs: if let Err(e) = app.emit(EVENT, Payload { percent }) {",
            ]
        );
    }

    #[test]
    fn the_abandon_event_names_the_devserver() {
        let (_dir, state) = test_state();
        let app = runtime_capability::tests::mock_mobile_app();
        let (tx, rx) = std::sync::mpsc::channel();
        app.listen("devserver-abandon", move |event| {
            let _ = tx.send(event.payload().to_string());
        });
        emit_devserver_abandon(app.handle(), &state, "gw:1").unwrap();
        assert_eq!(rx.try_recv().as_deref(), Ok("\"gw:1\""));
    }

    #[tokio::test]
    async fn reconnect_devserver_for_window_reconnects_and_reopens_active_window() {
        let hold_workspaces = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let workspaces_entered = Arc::new(tokio::sync::Notify::new());
        let release_workspaces = Arc::new(tokio::sync::Notify::new());
        let hold_for_route = Arc::clone(&hold_workspaces);
        let entered_for_route = Arc::clone(&workspaces_entered);
        let release_for_route = Arc::clone(&release_workspaces);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let identity_origin = format!("http://{addr}");
        let proxy_apex = format!("http://localtest.me:{}", addr.port());
        let proxy_origin = format!("http://alice--bbbbbbbbbbbb.p1.localtest.me:{}", addr.port());
        let proxy_for_entry = proxy_origin.clone();
        let ds64 = "b".repeat(64);
        let ds64_entry = ds64.clone();

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post(move || {
                    let proxy_origin = proxy_for_entry.clone();
                    let ds64 = ds64_entry.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "owner_user_id": uuid::Uuid::from_u128(7),
                            "username": "alice",
                            "devserver_id": ds64,
                            "proxy_origin": proxy_origin,
                            "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                            "entry_credential": "entry-cred-reconn",
                        }))
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-reconn; Path=/; HttpOnly; Max-Age=120",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-reconn; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(move || {
                    let hold = Arc::clone(&hold_for_route);
                    let entered = Arc::clone(&entered_for_route);
                    let release = Arc::clone(&release_for_route);
                    async move {
                        if hold.load(Ordering::Acquire) {
                            entered.notify_one();
                            release.notified().await;
                        }
                        axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                    }
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(|| async {
                    let mut rec = sample_remote_record(
                        "lib-reconn",
                        "w-reopen",
                        chan_server::WindowKind::Workspace,
                    );
                    rec.prefix = "/notes".into();
                    axum::Json(vec![rec])
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "color": "#223344" })) }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let gateway_id = "gw-reconn";
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways.push(config::Gateway {
                id: gateway_id.into(),
                url: identity_origin.clone(),
                label: "Gateway".into(),
                enabled: true,
                added_at: 0,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_key_file: None,
                wireguard_pending_enrollment: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_protection: Default::default(),
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: identity_origin.clone(),
                mobile_authorize_url: format!("{identity_origin}/mobile/authorize"),
                mobile_entry_url: format!("{identity_origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{identity_origin}/mobile/v1/devservers"),
                devserver_proxy_origin: proxy_apex,
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![gateway::RosterDevserver {
                owner_user_id: uuid::Uuid::from_u128(7),
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "workstation".into(),
                online: true,
                shared: false,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-reconn".into(),
                secret: "secret-reconn".into(),
                label: "reconn".into(),
                expires_at: String::new(),
            },
        );
        let synth_id = gateway::synthesized_row_id(gateway_id, "alice", &ds64);
        state
            .devserver_feed
            .seed_library_id(synth_id.clone(), "lib-reconn".into());

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let stale_url = format!("{proxy_origin}/notes/index.html?w=w-reopen&lib=lib-reconn");
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(stale_url.parse().unwrap()),
        )
        .build()
        .unwrap();

        reconnect_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .expect("reconnect succeeds and reopens active window");

        assert!(state.devservers.is_connected(&synth_id));
        let reopened = main.url().unwrap();
        assert_eq!(reopened.origin().ascii_serialization(), proxy_origin);
        let q = query_map(&reopened);
        assert_eq!(q.get("w").map(String::as_str), Some("w-reopen"));
        assert_eq!(q.get("lib").map(String::as_str), Some("lib-reconn"));
        assert_eq!(q.get("pane").map(String::as_str), Some("#223344"));

        // If the window record no longer exists after reconnect, return home.
        close_preflight::record_native_vocabulary(&state, None);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let gone_url: url::Url = format!("{proxy_origin}/notes/index.html?w=w-gone&lib=lib-reconn")
            .parse()
            .unwrap();
        main.navigate(gone_url.clone()).unwrap();
        state.set_committed_url_for_test(Some(gone_url));
        reconnect_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .expect("reconnect with gone window navigates home");
        assert!(same_page(&main.url().unwrap(), &home));

        state.remove_devserver(&synth_id);
        for restart in [true, false] {
            main.navigate(stale_url.parse().unwrap()).unwrap();
            state.set_committed_url_for_test(Some(stale_url.parse().unwrap()));
            close_preflight::record_native_vocabulary(&state, None);
            state.set_committed_last_remote_origin(Some((proxy_origin.clone(), synth_id.clone())));
            hold_workspaces.store(true, Ordering::Release);
            let app_for_connect = app.handle().clone();
            let state_for_connect = Arc::clone(&state);
            let main_for_connect = main.clone();
            let id_for_connect = synth_id.clone();
            let pending = tokio::spawn(async move {
                if restart {
                    reconnect_devserver_for_window_impl(
                        &app_for_connect,
                        &state_for_connect,
                        &main_for_connect,
                    )
                    .await
                    .map(|_| ())
                } else {
                    connect_devserver(app_for_connect, state_for_connect, id_for_connect).await
                }
            });
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                workspaces_entered.notified(),
            )
            .await
            .expect("pending connect reached the held workspace response");
            abandon_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect("Abandon reaches Computers while a connect is pending");
            assert_eq!(settle_abandon(&state).await, synth_id);
            assert!(same_page(&main.url().unwrap(), &home));
            let feed_starts = state.feed_connect_starts.lock().unwrap().len();
            release_workspaces.notify_one();
            let result = tokio::time::timeout(std::time::Duration::from_secs(3), pending)
                .await
                .expect("pending connect settled after Abandon")
                .expect("pending task did not panic");
            assert!(
                result.is_err(),
                "Abandon must invalidate the pending connect"
            );
            assert!(!state.devservers.is_connected(&synth_id));
            assert!(state
                .devserver_feed
                .record_for_window_id("w-reopen")
                .is_none());
            assert_eq!(state.feed_connect_starts.lock().unwrap().len(), feed_starts);
            assert!(same_page(&main.url().unwrap(), &home));
        }

        // The final generation check must be atomic with registration: Abandon
        // can arrive after the last remote fetch and its preceding recheck.
        hold_workspaces.store(false, Ordering::Release);
        let commit_entered = Arc::new(tokio::sync::Notify::new());
        let commit_release = Arc::new(tokio::sync::Notify::new());
        *state.connect_before_commit.lock().unwrap() =
            Some((Arc::clone(&commit_entered), Arc::clone(&commit_release)));
        main.navigate(stale_url.parse().unwrap()).unwrap();
        state.set_committed_url_for_test(Some(stale_url.parse().unwrap()));
        close_preflight::record_native_vocabulary(&state, None);
        state.set_committed_last_remote_origin(Some((proxy_origin.clone(), synth_id.clone())));
        let app_for_connect = app.handle().clone();
        let state_for_connect = Arc::clone(&state);
        let main_for_connect = main.clone();
        let pending = tokio::spawn(async move {
            reconnect_devserver_for_window_impl(
                &app_for_connect,
                &state_for_connect,
                &main_for_connect,
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), commit_entered.notified())
            .await
            .expect("connect reached its final registration seam");
        abandon_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .unwrap();
        assert_eq!(settle_abandon(&state).await, synth_id);
        let feed_starts = state.feed_connect_starts.lock().unwrap().len();
        commit_release.notify_one();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(3), pending)
                .await
                .expect("late commit settled")
                .expect("late commit task did not panic")
                .is_err()
        );
        assert!(!state.devservers.is_connected(&synth_id));
        assert_eq!(state.feed_connect_starts.lock().unwrap().len(), feed_starts);
        assert!(same_page(&main.url().unwrap(), &home));
        *state.connect_before_commit.lock().unwrap() = None;
        hold_workspaces.store(true, Ordering::Release);

        // Abandon must cancel the registered feed before its own teardown:
        // hold that teardown at listener proof while the connect leaves commit.
        hold_workspaces.store(false, Ordering::Release);
        let after_commit_entered = Arc::new(tokio::sync::Notify::new());
        let after_commit_release = Arc::new(tokio::sync::Notify::new());
        *state.connect_after_commit.lock().unwrap() = Some((
            Arc::clone(&after_commit_entered),
            Arc::clone(&after_commit_release),
        ));
        state.remove_devserver(&synth_id);
        main.navigate(stale_url.parse().unwrap()).unwrap();
        state.set_committed_url_for_test(Some(stale_url.parse().unwrap()));
        close_preflight::record_native_vocabulary(&state, None);
        state.set_committed_last_remote_origin(Some((proxy_origin.clone(), synth_id.clone())));
        let proof_guard = state.listener_recovery_lock.lock().await;
        let app_for_connect = app.handle().clone();
        let state_for_connect = Arc::clone(&state);
        let main_for_connect = main.clone();
        let pending = tokio::spawn(async move {
            reconnect_devserver_for_window_impl(
                &app_for_connect,
                &state_for_connect,
                &main_for_connect,
            )
            .await
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            after_commit_entered.notified(),
        )
        .await
        .expect("connection committed before the feed task starts");
        let feed_cancel = state
            .devserver_cancel_for_test(&synth_id)
            .expect("committed connection owns a feed cancel token");
        let app_for_abandon = app.handle().clone();
        let state_for_abandon = Arc::clone(&state);
        let main_for_abandon = main.clone();
        let abandoning = tokio::spawn(async move {
            abandon_devserver_for_window_impl(
                &app_for_abandon,
                &state_for_abandon,
                &main_for_abandon,
            )
            .await
        });
        // Abandon must not invalidate the connection while listener proof is
        // still blocked, and must cancel the registered feed as soon as
        // listener proof succeeds and departure commits.
        tokio::task::yield_now().await;
        assert!(
            !feed_cancel.is_cancelled(),
            "Abandon must wait for listener proof before invalidating the connection"
        );
        drop(proof_guard);
        tokio::time::timeout(std::time::Duration::from_secs(3), feed_cancel.cancelled())
            .await
            .expect("Abandon cancels the committed feed once listener proof succeeds");
        abandoning.await.unwrap().unwrap();
        let feed_starts = state.feed_connect_starts.lock().unwrap().len();
        after_commit_release.notify_one();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(3), pending)
                .await
                .expect("reconnect settled after feed cancellation")
                .expect("reconnect task did not panic")
                .is_err()
        );
        assert_eq!(state.feed_connect_starts.lock().unwrap().len(), feed_starts);
        assert_eq!(settle_abandon(&state).await, synth_id);
        assert!(!state.devservers.is_connected(&synth_id));
        assert!(same_page(&main.url().unwrap(), &home));
        *state.connect_after_commit.lock().unwrap() = None;

        // The generation belongs to the attempt's start, before it queues
        // behind another holder of this devserver's policy lock.
        state.remove_devserver(&synth_id);
        main.navigate(stale_url.parse().unwrap()).unwrap();
        state.set_committed_url_for_test(Some(stale_url.parse().unwrap()));
        close_preflight::record_native_vocabulary(&state, None);
        state.set_committed_last_remote_origin(Some((proxy_origin.clone(), synth_id.clone())));
        let policy_lock = state.native_policy_lock(&synth_id);
        let policy_guard = policy_lock.lock().await;
        let app_for_connect = app.handle().clone();
        let state_for_connect = Arc::clone(&state);
        let id_for_connect = synth_id.clone();
        let pending = tokio::spawn(async move {
            connect_devserver(app_for_connect, state_for_connect, id_for_connect).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if state
                    .devserver_connecting
                    .lock()
                    .unwrap()
                    .contains(&synth_id)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("connect reached the held policy lock");
        abandon_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .unwrap();
        assert_eq!(settle_abandon(&state).await, synth_id);
        drop(policy_guard);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(3), pending)
                .await
                .expect("connect settled after policy lock released")
                .expect("connect task did not panic")
                .is_err()
        );
        assert!(!state.devservers.is_connected(&synth_id));
        assert!(same_page(&main.url().unwrap(), &home));
        hold_workspaces.store(true, Ordering::Release);

        // Computers, Close, and Back leave the connection usable, but a
        // reconnect started on their old page must not undo their navigation.
        for departure in ["computers", "close", "back"] {
            state.remove_devserver(&synth_id);
            main.navigate(stale_url.parse().unwrap()).unwrap();
            state.set_committed_url_for_test(Some(stale_url.parse().unwrap()));
            close_preflight::record_native_vocabulary(&state, None);
            state.set_committed_last_remote_origin(Some((proxy_origin.clone(), synth_id.clone())));
            let app_for_connect = app.handle().clone();
            let state_for_connect = Arc::clone(&state);
            let main_for_connect = main.clone();
            let pending = tokio::spawn(async move {
                reconnect_devserver_for_window_impl(
                    &app_for_connect,
                    &state_for_connect,
                    &main_for_connect,
                )
                .await
            });
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                workspaces_entered.notified(),
            )
            .await
            .expect("reconnect reached the held workspace response");
            match departure {
                "computers" => {
                    show_computers_for_window_impl(&main, &state).await.unwrap();
                }
                "close" => {
                    request_close_window_impl(&main, &state).await.unwrap();
                }
                _ => mobile_auth::navigate_main_to_launcher(&main, &state).unwrap(),
            }
            release_workspaces.notify_one();
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(3), pending)
                    .await
                    .expect("reconnect settled after navigation")
                    .expect("reconnect task did not panic")
                    .is_err()
            );
            assert!(same_page(&main.url().unwrap(), &home));
        }

        // Show and the Back command can wait for listener proof while a
        // reconnect answers. Their early epoch claim must win during that wait.
        for departure in ["computers", "back"] {
            state.remove_devserver(&synth_id);
            main.navigate(stale_url.parse().unwrap()).unwrap();
            state.set_committed_url_for_test(Some(stale_url.parse().unwrap()));
            close_preflight::record_native_vocabulary(&state, None);
            state.set_committed_last_remote_origin(Some((proxy_origin.clone(), synth_id.clone())));
            let proof_guard = state.listener_recovery_lock.lock().await;
            let app_for_connect = app.handle().clone();
            let state_for_connect = Arc::clone(&state);
            let main_for_connect = main.clone();
            let pending = tokio::spawn(async move {
                reconnect_devserver_for_window_impl(
                    &app_for_connect,
                    &state_for_connect,
                    &main_for_connect,
                )
                .await
            });
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                workspaces_entered.notified(),
            )
            .await
            .expect("reconnect reached the held workspace response");
            let epoch_before = state.navigation_epoch();
            let main_for_departure = main.clone();
            let state_for_departure = Arc::clone(&state);
            let app_for_departure = app.handle().clone();
            let leaving = tokio::spawn(async move {
                if departure == "computers" {
                    show_computers_for_window_impl(&main_for_departure, &state_for_departure).await
                } else {
                    mobile_auth::mobile_back_to_computers(
                        main_for_departure,
                        app_for_departure.state::<Arc<AppState>>(),
                        None,
                        None,
                    )
                    .await
                }
            });
            let claimed = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    let current = state.navigation_epoch();
                    if current != epoch_before {
                        break current;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("departure claimed navigation before listener proof");
            assert!(!leaving.is_finished());
            release_workspaces.notify_one();
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(3), pending)
                    .await
                    .expect("reconnect settled during listener proof")
                    .expect("reconnect task did not panic")
                    .is_err()
            );
            assert_eq!(main.url().unwrap().as_str(), stale_url);
            assert_eq!(state.navigation_epoch(), claimed);
            drop(proof_guard);
            leaving.await.unwrap().unwrap();
            assert!(same_page(&main.url().unwrap(), &home));
        }

        // The old request must stop when Abandon wins, so a new Connect from
        // Computers can reach the remote even while that old reply is held.
        for restart in [true, false] {
            state.remove_devserver(&synth_id);
            main.navigate(stale_url.parse().unwrap()).unwrap();
            state.set_committed_url_for_test(Some(stale_url.parse().unwrap()));
            close_preflight::record_native_vocabulary(&state, None);
            state.set_committed_last_remote_origin(Some((proxy_origin.clone(), synth_id.clone())));
            hold_workspaces.store(true, Ordering::Release);
            let app_for_old = app.handle().clone();
            let state_for_old = Arc::clone(&state);
            let main_for_old = main.clone();
            let id_for_old = synth_id.clone();
            let old = tokio::spawn(async move {
                if restart {
                    reconnect_devserver_for_window_impl(&app_for_old, &state_for_old, &main_for_old)
                        .await
                        .map(|_| ())
                } else {
                    connect_devserver(app_for_old, state_for_old, id_for_old).await
                }
            });
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                workspaces_entered.notified(),
            )
            .await
            .expect("old connect reached the held workspace reply");
            abandon_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .unwrap();
            assert_eq!(settle_abandon(&state).await, synth_id);
            assert!(tokio::time::timeout(std::time::Duration::from_secs(2), old)
                .await
                .expect("Abandon must stop the old connect without a remote reply")
                .expect("old connect task did not panic")
                .is_err());
            assert!(!state
                .devserver_connecting
                .lock()
                .unwrap()
                .contains(&synth_id));
            let app_for_new = app.handle().clone();
            let state_for_new = Arc::clone(&state);
            let id_for_new = synth_id.clone();
            let new = tokio::spawn(async move {
                connect_devserver(app_for_new, state_for_new, id_for_new).await
            });
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                workspaces_entered.notified(),
            )
            .await
            .expect("new Connect reached the remote before the old reply was released");
            release_workspaces.notify_waiters();
            tokio::time::timeout(std::time::Duration::from_secs(3), new)
                .await
                .expect("new Connect settled")
                .expect("new Connect task did not panic")
                .expect("new Connect succeeded");
            assert!(state.devservers.is_connected(&synth_id));
        }

        // Disconnect during a first connect, before it commits: the teardown
        // finds no connection and no selected page, so only the disconnect's
        // own invalidation stops the commit.
        disconnect_devserver(app.handle(), &state, &synth_id).await;
        assert!(state.selected_wireguard_snapshot().is_none());
        hold_workspaces.store(false, Ordering::Release);
        let commit_entered = Arc::new(tokio::sync::Notify::new());
        let commit_release = Arc::new(tokio::sync::Notify::new());
        *state.connect_before_commit.lock().unwrap() =
            Some((Arc::clone(&commit_entered), Arc::clone(&commit_release)));
        let connecting = tokio::spawn(connect_devserver(
            app.handle().clone(),
            Arc::clone(&state),
            synth_id.clone(),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(3), commit_entered.notified())
            .await
            .expect("the first connect reached its commit");
        disconnect_devserver(app.handle(), &state, &synth_id).await;
        commit_release.notify_one();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(3), connecting)
                .await
                .expect("the overtaken connect settled")
                .expect("the overtaken connect did not panic")
                .is_err(),
            "a gateway connect overtaken by a disconnect must not commit"
        );
        assert!(!state.devservers.is_connected(&synth_id));
        *state.connect_before_commit.lock().unwrap() = None;

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn f3_f6_stopped_tunnel_refuses_reconnect_until_reconcile_saved_recovers() {
        use std::sync::atomic::Ordering;

        let peer_port_cell = Arc::new(std::sync::OnceLock::<u16>::new());
        let ds64 = "b".repeat(64);
        let owner_user_id = uuid::Uuid::from_u128(7);

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post({
                    let peer_port_cell = Arc::clone(&peer_port_cell);
                    let ds64 = ds64.clone();
                    move |axum::Json(req): axum::Json<serde_json::Value>| {
                        let peer_port_cell = Arc::clone(&peer_port_cell);
                        let ds64 = ds64.clone();
                        async move {
                            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("/");
                            let port = *peer_port_cell.get().expect("peer port set");
                            let proxy_origin =
                                format!("http://alice--bbbbbbbbbbbb.p1.localtest.me:{port}");
                            axum::Json(serde_json::json!({
                                "owner_user_id": owner_user_id,
                                "username": "alice",
                                "devserver_id": ds64,
                                "proxy_origin": proxy_origin,
                                "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                                "entry_credential": format!("entry-cred-f3f6:{path}"),
                            }))
                        }
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|body: String| async move {
                    let cred = url::form_urlencoded::parse(body.as_bytes())
                        .find(|(k, _)| k == "credential")
                        .map(|(_, v)| v.into_owned())
                        .expect("credential form field");
                    let location = cred
                        .strip_prefix("entry-cred-f3f6:")
                        .expect("expected entry credential prefix")
                        .to_string();
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", location)
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-f3f6; Path=/; HttpOnly; Max-Age=120",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-f3f6; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async { axum::Json(Vec::<chan_server::LauncherWorkspace>::new()) }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(|| async {
                    let mut rec = sample_remote_record(
                        "lib-reconn",
                        "w-reopen",
                        chan_server::WindowKind::Workspace,
                    );
                    rec.prefix = "/notes".into();
                    axum::Json(vec![rec])
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "color": "#223344" })) }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let axum_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(Arc::clone(&store)));
        let fabric = wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let gateway_id = "gw-f3f6";
        let client_key = wireguard_keys::generate(dir.path(), gateway_id).unwrap();
        let peer =
            wireguard::tests::start_loopback_peer_forwarder(&client_key.public_key, axum_addr)
                .await;
        peer_port_cell.set(peer.http_port).unwrap();

        let identity_origin = format!("http://{axum_addr}");
        let proxy_apex = format!("http://localtest.me:{}", peer.http_port);
        let proxy_origin = format!(
            "http://alice--bbbbbbbbbbbb.p1.localtest.me:{}",
            peer.http_port
        );

        let mut gw_cfg: config::Gateway = serde_json::from_value(serde_json::json!({
            "id": gateway_id,
            "url": identity_origin,
        }))
        .unwrap();
        gw_cfg.wireguard_public_key = Some(client_key.public_key.clone());
        gw_cfg.wireguard_enrolled_key = Some(client_key.public_key);
        gw_cfg.wireguard_key_file = Some(client_key.path.clone());
        gw_cfg.wireguard_enrollment = Some(config::WireguardEnrollment {
            key_file: client_key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![config::WireguardIngress {
                id: "p1".into(),
                endpoint: peer.endpoint.clone(),
                public_key: peer.public_key.clone(),
                hosts: vec![config::WireguardHost {
                    name: "*.p1.localtest.me".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            }],
        });
        let prepared = wireguard::prepare(&gw_cfg);
        gw_cfg.wireguard_protection = prepared.protection;
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw_cfg);
            guard.save(&cfg).unwrap();
        }
        wireguard::reconcile_saved(&state, gateway_id).unwrap();
        fabric.settled_gateway(gateway_id).await.unwrap();

        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: identity_origin.clone(),
                mobile_authorize_url: format!("{identity_origin}/mobile/authorize"),
                mobile_entry_url: format!("{identity_origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{identity_origin}/mobile/v1/devservers"),
                devserver_proxy_origin: proxy_apex,
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![gateway::RosterDevserver {
                owner_user_id,
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "workstation".into(),
                online: true,
                shared: false,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-f3f6".into(),
                secret: "secret-f3f6".into(),
                label: "f3f6".into(),
                expires_at: String::new(),
            },
        );
        let (_lib_home, _notify) = install_test_embedded(&state).await;

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let app_for_invalidate = app.handle().clone();
        let _ = state
            .gateway_manager
            .transport_invalidate
            .set(Arc::new(move |id, change| {
                let state = app_for_invalidate.state::<Arc<AppState>>();
                wireguard::invalidate_native(&app_for_invalidate, &state, id, change);
            }));
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External("http://127.0.0.1:8471/?t=boot".parse().unwrap()),
        )
        .build()
        .unwrap();
        let synth_id = gateway::synthesized_row_id(gateway_id, "alice", &ds64);

        devserver::with_test_wireguard_http(fabric.proxy_client(), async {
            connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("initial rostered connect over WireGuard");
            let rec = state
                .devserver_feed
                .record_for_window_id("w-reopen")
                .expect("w-reopen in feed")
                .1;
            mobile_auth::mobile_open_existing_window_with_app(
                app.handle(),
                &state,
                &synth_id,
                &rec,
            )
            .await
            .expect("open existing window over WireGuard");
            assert!(state
                .devservers
                .get(&synth_id)
                .unwrap()
                .gateway
                .as_ref()
                .unwrap()
                .access
                .is_some());
            assert!(peer.hits.load(Ordering::Relaxed) > 0);
            assert_eq!(
                main.url().unwrap().origin().ascii_serialization(),
                proxy_origin
            );
            close_preflight::record_native_vocabulary(&state, None);

            // Stop p1's WireGuard tunnel; reconnect must fail closed with STOPPED.
            fabric
                .shut_down_ingress_for_test(gateway_id, &format!("{gateway_id}/p1"))
                .await;
            assert_eq!(
                fabric.view(gateway_id).0.as_deref(),
                Some("stopped; connect the gateway again")
            );
            let remote_before_err = main.url().unwrap();
            let epoch_before_err = state.navigation_epoch();
            let err = reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect_err("reconnect must fail closed while tunnel is stopped");
            assert!(err.contains("stopped; connect the gateway again"), "{err}");
            assert!(!state.devservers.is_connected(&synth_id));
            assert_eq!(
                main.url().unwrap(),
                remote_before_err,
                "failed WireGuard reconnect must keep main on the remote DisconnectOverlay page"
            );
            assert!(
                state.selected_wireguard_snapshot().is_some(),
                "failed WireGuard reconnect must keep selected_wireguard intact"
            );

            // Recover via reconcile_saved and reconnect cleanly without bouncing via loopback.
            wireguard::reconcile_saved(&state, gateway_id).unwrap();
            fabric.settled_gateway(gateway_id).await.unwrap();

            let hits_before = peer.hits.load(Ordering::Relaxed);
            reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect("reconnect succeeds after tunnel recovery");
            assert!(state.devservers.is_connected(&synth_id));
            assert!(state
                .devservers
                .get(&synth_id)
                .unwrap()
                .gateway
                .as_ref()
                .unwrap()
                .access
                .is_some());
            assert_eq!(
                state.navigation_epoch(),
                epoch_before_err + 1,
                "successful WireGuard reconnect must navigate directly without bouncing via loopback"
            );
            let reopened = main.url().unwrap();
            assert_eq!(reopened.origin().ascii_serialization(), proxy_origin);
            let q = query_map(&reopened);
            assert_eq!(q.get("w").map(String::as_str), Some("w-reopen"));
            assert_eq!(q.get("lib").map(String::as_str), Some("lib-reconn"));
            assert_eq!(q.get("pane").map(String::as_str), Some("#223344"));
            assert!(peer.hits.load(Ordering::Relaxed) > hits_before);

            // A restart-only reconcile while the connection is still live must
            // retire the connection, keep `"main"` parked with off-list links
            // refused, and let a subsequent policy change still return `"main"`
            // home even with no reconnect in between.
            let gen_before_restart = state.native_policy_generation(&synth_id);
            fabric
                .shut_down_ingress_for_test(gateway_id, &format!("{gateway_id}/p1"))
                .await;
            wireguard::reconcile_saved(&state, gateway_id).unwrap();
            fabric.settled_gateway(gateway_id).await.unwrap();
            assert!(!state.devservers.is_connected(&synth_id));
            assert!(state.native_policy_generation(&synth_id) > gen_before_restart);
            assert_eq!(main.url().unwrap(), reopened);
            assert!(state.selected_wireguard_snapshot().is_some());
            assert!(state.last_remote_origin_snapshot().is_some());
            assert_eq!(
                navigation::decide_main(&state, &format!("{proxy_origin}/notes").parse().unwrap()),
                navigation::Decision::Refuse,
                "parked origin must leave the live allow-list after restart-only retire"
            );
            assert_eq!(
                navigation::decide_main(&state, &format!("{proxy_origin}/?t=secret").parse().unwrap()),
                navigation::Decision::Refuse,
                "parked origin bearer link must be refused"
            );
            assert_eq!(
                navigation::decide_main(&state, &"http://127.0.0.1:9999/".parse().unwrap()),
                navigation::Decision::Refuse,
                "off-list loopback link must be refused while parked"
            );
            assert_eq!(
                navigation::decide_main(&state, &"https://example.com/".parse().unwrap()),
                navigation::Decision::OpenExternally,
                "off-list external link must never navigate the parked WebView"
            );

            // A real policy change (disabling the gateway) with no reconnect in
            // between must still bump generation, clear WireGuard tracking, and
            // return `"main"` home.
            let gen_before_disable = state.native_policy_generation(&synth_id);
            {
                let mut guard = store.lock().unwrap();
                let mut cfg = guard.get().unwrap();
                cfg.gateways
                    .iter_mut()
                    .find(|g| g.id == gateway_id)
                    .unwrap()
                    .enabled = false;
                guard.save(&cfg).unwrap();
            }
            wireguard::reconcile_saved(&state, gateway_id).unwrap();
            fabric.settled_gateway(gateway_id).await.unwrap();
            assert!(!state.devservers.is_connected(&synth_id));
            assert!(state.native_policy_generation(&synth_id) > gen_before_disable);
            assert!(
                state.selected_wireguard_snapshot().is_none(),
                "policy change reconcile must clear selected_wireguard"
            );
            assert!(
                state.last_remote_origin_snapshot().is_none(),
                "policy change reconcile must return main home and clear last_remote_origin"
            );
            assert!(
                navigation::main_is_home(&state, &main.url().unwrap()),
                "policy change reconcile must navigate main back to home"
            );
        })
        .await;

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn f6_f7_create_mutate_close_and_focus_observe_shared_feed() {
        let mut seed_rec =
            sample_remote_record("lib-1", "w-seed", chan_server::WindowKind::Workspace);
        seed_rec.prefix = "/notes-1a2b".into();
        let windows_store = Arc::new(Mutex::new(vec![seed_rec]));

        let router = axum::Router::new()
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(vec![chan_server::LauncherWorkspace {
                        workspace_id: "notes-1a2b".into(),
                        path: "/srv/notes".into(),
                        status: chan_server::WorkspaceStatus::Running,
                        error: None,
                        label: "notes".into(),
                        on: true,
                        library_id: Some("lib-1".into()),
                        devserver_id: None,
                        prefix: "notes-1a2b".into(),
                    }])
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::post({
                    let windows_store = Arc::clone(&windows_store);
                    move |axum::Json(req): axum::Json<chan_server::CreateWindow>| {
                        let windows_store = Arc::clone(&windows_store);
                        async move {
                            let mut rec = sample_remote_record("lib-1", "w-new-1", req.kind);
                            rec.workspace_path = req.workspace_path;
                            rec.prefix = "/notes-1a2b".into();
                            rec.hidden = false;
                            windows_store.lock().unwrap().push(rec.clone());
                            axum::Json(rec)
                        }
                    }
                })
                .get({
                    let windows_store = Arc::clone(&windows_store);
                    move || {
                        let windows_store = Arc::clone(&windows_store);
                        async move { axum::Json(windows_store.lock().unwrap().clone()) }
                    }
                }),
            )
            .route(
                "/api/library/windows/{id}/visibility",
                axum::routing::post({
                    let windows_store = Arc::clone(&windows_store);
                    move |axum::extract::Path(id): axum::extract::Path<String>,
                          axum::Json(body): axum::Json<serde_json::Value>| {
                        let windows_store = Arc::clone(&windows_store);
                        async move {
                            let hidden = body["hidden"].as_bool().unwrap_or(false);
                            if let Some(row) = windows_store
                                .lock()
                                .unwrap()
                                .iter_mut()
                                .find(|r| r.window_id == id)
                            {
                                row.hidden = hidden;
                            }
                            axum::http::StatusCode::NO_CONTENT
                        }
                    }
                }),
            )
            .route(
                "/api/library/windows/{id}/label",
                axum::routing::put({
                    let windows_store = Arc::clone(&windows_store);
                    move |axum::extract::Path(id): axum::extract::Path<String>,
                          axum::Json(body): axum::Json<serde_json::Value>| {
                        let windows_store = Arc::clone(&windows_store);
                        async move {
                            let label = body["label"].as_str().unwrap_or("").to_string();
                            if let Some(row) = windows_store
                                .lock()
                                .unwrap()
                                .iter_mut()
                                .find(|r| r.window_id == id)
                            {
                                row.label = label;
                            }
                            axum::http::StatusCode::NO_CONTENT
                        }
                    }
                }),
            )
            .route(
                "/api/library/windows/{id}",
                axum::routing::delete({
                    let windows_store = Arc::clone(&windows_store);
                    move |axum::extract::Path(id): axum::extract::Path<String>| {
                        let windows_store = Arc::clone(&windows_store);
                        async move {
                            let mut guard = windows_store.lock().unwrap();
                            let before = guard.len();
                            guard.retain(|r| r.window_id != id);
                            if guard.len() < before {
                                axum::http::StatusCode::NO_CONTENT
                            } else {
                                axum::http::StatusCode::NOT_FOUND
                            }
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let (_lib_home, notify) = install_test_embedded(&state).await;
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-f6f7");
        state.devservers.set(
            "gw:1".into(),
            devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: String::new(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );
        state.devserver_feed.register_windows(
            "gw:1".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(
                windows_store.lock().unwrap().clone(),
            ))),
        );

        let app = tauri::test::mock_app();
        let seed_url = format!("{origin}/notes-1a2b/index.html?w=w-seed&lib=lib-1");
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(seed_url.parse().unwrap()),
        )
        .build()
        .unwrap();

        // 1. Create via single-webview command -> feed + notify + navigation.
        let notified = notify.notified();
        create_library_window_impl(
            app.handle(),
            &state,
            &main,
            chan_server::WindowKind::Workspace,
            Some("notes-1a2b".into()),
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .expect("create notifies library change");
        assert!(state
            .devserver_feed
            .record_for_window_id("w-new-1")
            .is_some());
        assert_eq!(
            query_map(&main.url().unwrap()).get("w").map(String::as_str),
            Some("w-new-1")
        );

        // 2. Hide via remote window_ops -> feed reflects hidden == true + notify.
        let notified = notify.notified();
        window_ops::hide_remote_window(&state, "gw:1", "w-new-1")
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .expect("hide notifies library change");
        assert!(
            state
                .devserver_feed
                .record_for_window_id("w-new-1")
                .unwrap()
                .1
                .hidden
        );

        // 3. Rename via remote window_ops -> feed reflects label + notify.
        let notified = notify.notified();
        window_ops::set_remote_window_label(&state, "w-new-1", "Renamed-Pair")
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .expect("label notifies library change");
        assert_eq!(
            state
                .devserver_feed
                .record_for_window_id("w-new-1")
                .unwrap()
                .1
                .label,
            "Renamed-Pair"
        );

        // 4. Focus from w-seed -> observes hidden == true in feed, unhides, preserves label, navigates.
        main.navigate(seed_url.parse().unwrap()).unwrap();
        state.set_committed_url_for_test(Some(seed_url.parse().unwrap()));
        let notified = notify.notified();
        focus_library_window_impl(app.handle(), &state, &main, "w-new-1".into())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .expect("focus unhide notifies library change");
        let focused_rec = state
            .devserver_feed
            .record_for_window_id("w-new-1")
            .unwrap()
            .1;
        assert!(!focused_rec.hidden);
        assert_eq!(focused_rec.label, "Renamed-Pair");
        assert_eq!(
            query_map(&main.url().unwrap()).get("w").map(String::as_str),
            Some("w-new-1")
        );

        // 5. Close via discard_devserver_window_in_state -> removes from feed + focus fails.
        let notified = notify.notified();
        assert!(discard_devserver_window_in_state(&state, "w-new-1")
            .await
            .unwrap());
        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .expect("discard notifies library change");
        assert!(state
            .devserver_feed
            .record_for_window_id("w-new-1")
            .is_none());
        let missing_err = focus_library_window_impl(app.handle(), &state, &main, "w-new-1".into())
            .await
            .expect_err("focusing closed window must fail");
        assert!(
            missing_err.contains("window w-new-1 was not found"),
            "{missing_err}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn f6_f8_show_computers_card_delivery_and_launcher_toggle() {
        // Platform crates assert the generated ACL; this shared test owns
        // navigation and card delivery.
        const EXACT_ORIGIN: &str = "https://alice--f6f8aabbccdd.p1.proxy.chan.app";
        const REMOTE_PAGE: &str =
            "https://alice--f6f8aabbccdd.p1.proxy.chan.app/notes/index.html?w=w-1&lib=lib-1";

        let app = runtime_capability::tests::mock_mobile_app();
        let (_dir, state) = test_state();
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();

        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        let other = runtime_capability::tests::window_at(&app, "other", REMOTE_PAGE);

        // Navigate main to remote origin, seed remote tracking + WireGuard selection + feed.
        state
            .devserver_feed
            .seed_library_id("gw:1".into(), "lib-1".into());
        main.navigate(REMOTE_PAGE.parse().unwrap()).unwrap();
        wireguard::select_for_test(&state, "gw:1", EXACT_ORIGIN);
        state
            .set_committed_last_remote_origin(Some((EXACT_ORIGIN.to_string(), "gw:1".to_string())));
        let epoch_before = state.navigation_epoch();

        show_computers_for_window_impl(&main, &state).await.unwrap();
        assert!(same_page(&main.url().unwrap(), &home));
        assert!(state.navigation_epoch() > epoch_before);
        assert!(state.selected_wireguard_snapshot().is_none());
        assert!(state.last_remote_origin_snapshot().is_none());
        assert_eq!(
            *state.pending_show_card.lock().unwrap(),
            Some(Some("gw:1".to_string()))
        );

        // Card delivery rejects non-main and non-loopback, then emits once on main at home.
        assert!(mobile_deliver_pending_show_card_impl(
            app.handle(),
            &other,
            &state,
            current_page(&state)
        )
        .is_err());
        main.navigate(REMOTE_PAGE.parse().unwrap()).unwrap();
        assert!(mobile_deliver_pending_show_card_impl(
            app.handle(),
            &main,
            &state,
            current_page(&state)
        )
        .is_err());

        main.navigate(home.clone()).unwrap();
        let (card_tx, mut card_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        main.listen("launcher-show-devserver-card", move |event| {
            let _ = card_tx.send(event.payload().to_string());
        });
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();
        let payload = card_rx.try_recv().expect("card event emitted");
        let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed["devserverId"], "gw:1");
        assert!(state.pending_show_card.lock().unwrap().is_none());
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();
        assert!(card_rx.try_recv().is_err());

        // toggle_launcher_panel returns home from remote and resets epoch/state, then is a no-op on loopback.
        main.navigate(REMOTE_PAGE.parse().unwrap()).unwrap();
        state.set_committed_url_for_test(Some(REMOTE_PAGE.parse().unwrap()));
        wireguard::select_for_test(&state, "gw:1", EXACT_ORIGIN);
        state
            .set_committed_last_remote_origin(Some((EXACT_ORIGIN.to_string(), "gw:1".to_string())));
        let epoch_remote = state.navigation_epoch();
        assert_eq!(
            toggle_launcher_panel_impl(&main, &state).await.unwrap(),
            MobileLeaveOutcome::Navigated
        );
        assert!(same_page(&main.url().unwrap(), &home));
        let epoch_home = state.navigation_epoch();
        assert!(epoch_home > epoch_remote);
        assert!(state.selected_wireguard_snapshot().is_none());
        assert!(state.last_remote_origin_snapshot().is_none());

        assert_eq!(
            toggle_launcher_panel_impl(&main, &state).await.unwrap(),
            MobileLeaveOutcome::stayed("already_on_launcher")
        );
        assert!(same_page(&main.url().unwrap(), &home));
        assert_eq!(state.navigation_epoch(), epoch_home);
    }

    #[tokio::test]
    async fn show_computers_switches_to_a_proved_origin_when_its_port_is_taken() {
        let (_dir, state) = test_state();
        let library_home = tempfile::tempdir().unwrap();
        let library =
            chan_workspace::Library::open_at(library_home.path().join("library.toml")).unwrap();
        let embedded = embedded::EmbeddedServer::for_tests_listening(library).await;
        let addr = embedded.addr();
        state
            .embedded
            .set(embedded)
            .map_err(|_| "already installed")
            .unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        let remote = "https://alice--aaaa.proxy.example/notes/index.html?w=w-1&lib=lib-1";
        let main = runtime_capability::tests::window_at(&app, "main", remote);
        app.manage(Arc::clone(&state));
        state.set_committed_last_remote_origin(Some((
            "https://alice--aaaa.proxy.example".into(),
            "gw:1".into(),
        )));
        state.embedded().unwrap().stop_listener_for_test().await;
        let blocker = embedded::bind_test_port_with_retry(addr).unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            show_computers_for_window_impl(&main, &state),
        )
        .await
        .unwrap()
        .unwrap();
        assert_ne!(state.embedded().unwrap().addr(), addr);
        assert_eq!(
            main.url().unwrap(),
            mobile_auth::mobile_launcher_url(&state).unwrap()
        );
        assert!(state.listeners_proved.load(Ordering::Acquire));
        assert!(state.last_listener_restart.lock().unwrap().1.is_some());
        drop(blocker);
    }

    #[tokio::test]
    async fn abandon_uses_a_fresh_proved_launcher_origin() {
        let (_dir, state) = test_state();
        let library_dir = tempfile::tempdir().unwrap();
        let server = embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(library_dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(server).ok().unwrap();
        let fabric = wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let addr = state.embedded().unwrap().addr();
        state.embedded().unwrap().stop_listener_for_test().await;
        let blocker = embedded::bind_test_port_with_retry(addr).unwrap();
        fabric.queue_proxy_probe_for_test(Ok(true));
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main =
            runtime_capability::tests::window_at(&app, "main", "https://remote.example/notes");

        abandon_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .unwrap();
        assert_ne!(state.embedded().unwrap().addr(), addr);
        assert_eq!(
            main.url().unwrap(),
            mobile_auth::mobile_launcher_url(&state).unwrap()
        );
        assert!(state.listeners_proved.load(Ordering::Acquire));
        drop(blocker);
    }

    #[tokio::test]
    async fn native_reload_reissues_the_current_url_without_page_javascript() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let app = runtime_capability::tests::mock_mobile_app();
        let remote = "https://alice--aaaa.proxy.example/notes/index.html?w=w-1&lib=lib-1";
        let main = runtime_capability::tests::window_at(&app, "main", remote);
        reload_window_impl(&main, &state).await.unwrap();
        assert_eq!(main.url().unwrap().as_str(), remote);
        assert_eq!(state.committed_url().as_ref().unwrap().as_str(), remote);
        assert!(reload_window_impl(&main, &state)
            .await
            .unwrap_err()
            .contains("too recently"));
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        main.navigate(home.clone()).unwrap();
        state.set_committed_url_for_test(Some(home.clone()));
        reload_window_impl(&main, &state).await.unwrap();
        assert_eq!(main.url().unwrap(), home);
    }

    #[tokio::test]
    async fn suspended_unproved_launcher_blocks_back_toggle_and_close() {
        use std::sync::atomic::Ordering;

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let app = runtime_capability::tests::mock_mobile_app();
        let remote: url::Url = "https://example.test/notes".parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote.as_str());
        state.set_committed_url_for_test(Some(remote.clone()));
        app.manage(Arc::clone(&state));
        state.listeners_proved.store(true, Ordering::Release);
        mobile_auth::suspend_mobile(app.handle()).unwrap();
        assert!(!state.listeners_proved.load(Ordering::Acquire));

        // User-initiated leaves must stay on the remote page without navigating
        // to computers_unavailable_url() when listeners are not proved.
        assert_eq!(
            toggle_launcher_panel_impl(&main, &state).await.unwrap(),
            MobileLeaveOutcome::stayed("launcher_unavailable")
        );
        assert_eq!(main.url().unwrap(), remote);
        assert_eq!(
            request_close_window_impl(&main, &state).await.unwrap(),
            MobileLeaveOutcome::stayed("launcher_unavailable")
        );
        assert_eq!(main.url().unwrap(), remote);
        assert!(!state.listeners_proved.load(Ordering::Acquire));

        // Immediate Back bypass on an unminted page parks on the native
        // unavailable page instead of navigating to an unproved loopback port.
        back_to_computers(app.handle());
        assert_eq!(main.url().unwrap().scheme(), "data");
        assert!(!state.listeners_proved.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn launcher_reload_requires_a_fresh_embedded_proof() {
        use std::sync::atomic::Ordering;

        let (dir, state) = test_state();
        let embedded = embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        mobile_auth::suspend_mobile(app.handle()).unwrap();
        assert!(!state.listeners_proved.load(Ordering::Acquire));
        reload_window_impl(&main, &state).await.unwrap();
        assert!(state.listeners_proved.load(Ordering::Acquire));
        assert_eq!(main.url().unwrap(), home);

        let server = state.embedded().unwrap();
        let old_addr = server.addr();
        let old_bearer = server.launcher_token();
        server.stop_listener_for_test().await;
        let holder = embedded::bind_test_port_with_retry(old_addr).unwrap();
        *state.last_reload.lock().unwrap() = None;
        reload_window_impl(&main, &state).await.unwrap();
        assert_ne!(server.addr(), old_addr);
        assert_ne!(server.launcher_token(), old_bearer);
        assert_eq!(
            main.url().unwrap(),
            mobile_auth::mobile_launcher_url(&state).unwrap()
        );
        assert_ne!(main.url().unwrap(), home);
        assert!(state.listeners_proved.load(Ordering::Acquire));
        drop(holder);
    }

    #[tokio::test]
    async fn native_reload_ignores_remote_token_flag_and_uses_current_page() {
        let (_dir, state) = test_state();
        let app = runtime_capability::tests::mock_mobile_app();
        let first = "https://alice--aaaa.proxy.example/notes";
        let second = "https://bob--bbbb.proxy.example/workspace";
        let main = runtime_capability::tests::window_at(&app, "main", first);
        app.manage(Arc::clone(&state));
        reload_window(main.clone(), app.state(), Some(true))
            .await
            .unwrap();
        assert_eq!(main.url().unwrap().as_str(), first);
        main.navigate(second.parse().unwrap()).unwrap();
        state.set_committed_url_for_test(Some(second.parse().unwrap()));
        reload_window(main.clone(), app.state(), Some(false))
            .await
            .unwrap();
        assert_eq!(main.url().unwrap().as_str(), second);
        assert!(reload_window(main.clone(), app.state(), Some(true))
            .await
            .unwrap_err()
            .contains("too recently"));
    }

    #[tokio::test]
    async fn f1_f9_context_boot_webview_and_embedded_launcher_align() {
        // The platform crates pin their context identifiers and versions.
        let app = runtime_capability::tests::mock_mobile_app();
        let (_dir, state) = test_state();
        let lib_home = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(lib_home.path().join("library.toml"))
            .expect("open library");
        let embedded = embedded::EmbeddedServer::for_tests_listening(library).await;
        embedded.install_devserver_feed(
            Arc::clone(&state.devserver_feed) as Arc<dyn chan_server::DevserverFeedSource>
        );
        let _ = state.embedded.set(embedded);
        let embedded = state.embedded().expect("embedded server installed");
        let launcher_url = mobile_auth::mobile_launcher_url(&state).unwrap();

        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(launcher_url.clone()),
        )
        .build()
        .unwrap();

        let vocab = native_vocabulary_for(app.handle());
        assert_eq!(vocab.version, app.package_info().version.to_string());
        let expected_cmds: Vec<String> = runtime_capability::GATEWAY_WINDOW_COMMANDS
            .iter()
            .map(|c| (*c).to_string())
            .collect();
        assert_eq!(vocab.commands, expected_cmds);

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let windows_url = format!("http://{}/api/library/windows", embedded.addr());
        let authed = client
            .get(&windows_url)
            .bearer_auth(embedded.launcher_token())
            .send()
            .await
            .unwrap();
        assert_eq!(authed.status(), reqwest::StatusCode::OK);
        let unauthed = client.get(&windows_url).send().await.unwrap();
        assert_eq!(unauthed.status(), reqwest::StatusCode::UNAUTHORIZED);

        assert_eq!(main.url().unwrap(), launcher_url);
    }

    #[tokio::test]
    async fn reconnect_devserver_for_window_unauthorized_cascade_clears_selected_and_returns_home()
    {
        use std::sync::atomic::{AtomicBool, Ordering};

        let reject_entry = Arc::new(AtomicBool::new(false));
        let peer_port_cell = Arc::new(std::sync::OnceLock::<u16>::new());
        let ds64 = "e".repeat(64);
        let owner_user_id = uuid::Uuid::from_u128(11);

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post({
                    let reject_entry = Arc::clone(&reject_entry);
                    let peer_port_cell = Arc::clone(&peer_port_cell);
                    let ds64 = ds64.clone();
                    move || {
                        let reject_entry = Arc::clone(&reject_entry);
                        let peer_port_cell = Arc::clone(&peer_port_cell);
                        let ds64 = ds64.clone();
                        async move {
                            if reject_entry.load(Ordering::Acquire) {
                                return axum::response::Response::builder()
                                    .status(axum::http::StatusCode::UNAUTHORIZED)
                                    .body(axum::body::Body::empty())
                                    .unwrap();
                            }
                            let port = *peer_port_cell.get().expect("peer port set");
                            let proxy_origin =
                                format!("http://alice--eeeeeeeeeeee.p1.localtest.me:{port}");
                            let body = serde_json::json!({
                                "owner_user_id": owner_user_id,
                                "username": "alice",
                                "devserver_id": ds64,
                                "proxy_origin": proxy_origin,
                                "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                                "entry_credential": "entry-cred-unauth",
                            });
                            axum::response::Response::builder()
                                .status(axum::http::StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(body.to_string()))
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-unauth; Path=/; HttpOnly; Max-Age=120",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-unauth; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(|| async {
                    let mut rec = sample_remote_record(
                        "lib-unauth",
                        "w-unauth",
                        chan_server::WindowKind::Workspace,
                    );
                    rec.prefix = "/notes".into();
                    axum::Json(vec![rec])
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "color": "#223344" })) }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let axum_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(Arc::clone(&store)));
        let fabric = wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let gateway_id = "gw-unauth";
        let client_key = wireguard_keys::generate(dir.path(), gateway_id).unwrap();
        let peer =
            wireguard::tests::start_loopback_peer_forwarder(&client_key.public_key, axum_addr)
                .await;
        peer_port_cell.set(peer.http_port).unwrap();

        let identity_origin = format!("http://{axum_addr}");
        let proxy_apex = format!("http://localtest.me:{}", peer.http_port);
        let proxy_origin = format!(
            "http://alice--eeeeeeeeeeee.p1.localtest.me:{}",
            peer.http_port
        );

        let mut gw_cfg: config::Gateway = serde_json::from_value(serde_json::json!({
            "id": gateway_id,
            "url": identity_origin,
        }))
        .unwrap();
        gw_cfg.wireguard_public_key = Some(client_key.public_key.clone());
        gw_cfg.wireguard_enrolled_key = Some(client_key.public_key);
        gw_cfg.wireguard_key_file = Some(client_key.path.clone());
        gw_cfg.wireguard_enrollment = Some(config::WireguardEnrollment {
            key_file: client_key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![config::WireguardIngress {
                id: "p1".into(),
                endpoint: peer.endpoint.clone(),
                public_key: peer.public_key.clone(),
                hosts: vec![config::WireguardHost {
                    name: "*.p1.localtest.me".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            }],
        });
        let prepared = wireguard::prepare(&gw_cfg);
        gw_cfg.wireguard_protection = prepared.protection;
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw_cfg);
            guard.save(&cfg).unwrap();
        }
        wireguard::reconcile_saved(&state, gateway_id).unwrap();
        fabric.settled_gateway(gateway_id).await.unwrap();

        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: identity_origin.clone(),
                mobile_authorize_url: format!("{identity_origin}/mobile/authorize"),
                mobile_entry_url: format!("{identity_origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{identity_origin}/mobile/v1/devservers"),
                devserver_proxy_origin: proxy_apex,
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![gateway::RosterDevserver {
                owner_user_id,
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "workstation".into(),
                online: true,
                shared: false,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-unauth".into(),
                secret: "secret-unauth".into(),
                label: "unauth".into(),
                expires_at: String::new(),
            },
        );
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(home.clone()),
        )
        .build()
        .unwrap();
        let synth_id = gateway::synthesized_row_id(gateway_id, "alice", &ds64);

        devserver::with_test_wireguard_http(fabric.proxy_client(), async {
            connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("initial rostered connect over WireGuard");
            let rec = state
                .devserver_feed
                .record_for_window_id("w-unauth")
                .expect("w-unauth in feed")
                .1;
            mobile_auth::mobile_open_existing_window_with_app(
                app.handle(),
                &state,
                &synth_id,
                &rec,
            )
            .await
            .expect("open existing window over WireGuard");
            assert_eq!(
                main.url().unwrap().origin().ascii_serialization(),
                proxy_origin
            );
            assert!(state.selected_wireguard_snapshot().is_some());
            close_preflight::record_native_vocabulary(&state, None);

            // Gateway revokes session (401); reconnect triggers cascade_disconnect -> stop_selected -> home.
            reject_entry.store(true, Ordering::Release);
            let err = reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect_err("401 entry must fail reconnect");
            assert!(err.contains("sign-in is no longer valid"), "{err}");

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let cleared = state.selected_wireguard_snapshot().is_none();
                let at_home = main.url().is_ok_and(|u| same_page(&u, &home));
                if cleared && at_home {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "unauthorized cascade did not clear selected_wireguard ({cleared}) and return home ({at_home})"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn reconnect_devserver_for_window_coalesces_when_connecting_and_returns_home_without_w_param(
    ) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let entry_hits = Arc::new(AtomicUsize::new(0));
        let entry_hits_r = Arc::clone(&entry_hits);
        let block_first_entry = Arc::new(AtomicBool::new(true));
        let block_first_entry_r = Arc::clone(&block_first_entry);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let identity_origin = format!("http://{addr}");
        let proxy_apex = format!("http://localtest.me:{}", addr.port());
        let proxy_origin = format!("http://alice--ffffffffffff.p1.localtest.me:{}", addr.port());
        let proxy_for_entry = proxy_origin.clone();
        let ds64 = "f".repeat(64);
        let ds64_entry = ds64.clone();

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post(move || {
                    let entry_hits = Arc::clone(&entry_hits_r);
                    let block_first_entry = Arc::clone(&block_first_entry_r);
                    let proxy_origin = proxy_for_entry.clone();
                    let ds64 = ds64_entry.clone();
                    async move {
                        entry_hits.fetch_add(1, Ordering::Relaxed);
                        if block_first_entry.swap(false, Ordering::AcqRel) {
                            std::future::pending::<()>().await;
                        }
                        axum::Json(serde_json::json!({
                            "owner_user_id": uuid::Uuid::from_u128(12),
                            "username": "alice",
                            "devserver_id": ds64,
                            "proxy_origin": proxy_origin,
                            "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                            "entry_credential": "entry-cred-missing-w",
                        }))
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-mw; Path=/; HttpOnly; Max-Age=120",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-mw; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(|| async {
                    axum::Json(vec![sample_remote_record(
                        "lib-mw",
                        "w-1",
                        chan_server::WindowKind::Workspace,
                    )])
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "color": "#112233" })) }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let gateway_id = "gw-mw";
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways.push(config::Gateway {
                id: gateway_id.into(),
                url: identity_origin.clone(),
                label: "Gateway".into(),
                enabled: true,
                added_at: 0,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_key_file: None,
                wireguard_pending_enrollment: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_protection: Default::default(),
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: identity_origin.clone(),
                mobile_authorize_url: format!("{identity_origin}/mobile/authorize"),
                mobile_entry_url: format!("{identity_origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{identity_origin}/mobile/v1/devservers"),
                devserver_proxy_origin: proxy_apex,
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![gateway::RosterDevserver {
                owner_user_id: uuid::Uuid::from_u128(12),
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "workstation".into(),
                online: true,
                shared: false,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-mw".into(),
                secret: "secret-mw".into(),
                label: "mw".into(),
                expires_at: String::new(),
            },
        );
        let synth_id = gateway::synthesized_row_id(gateway_id, "alice", &ds64);
        state
            .devserver_feed
            .seed_library_id(synth_id.clone(), "lib-mw".into());

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let url_without_w = format!("{proxy_origin}/notes/index.html?lib=lib-mw");
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(url_without_w.parse().unwrap()),
        )
        .build()
        .unwrap();

        // An in-flight reconnect refuses explicitly instead of acknowledging a no-op.
        state
            .devserver_connecting
            .lock()
            .unwrap()
            .insert(synth_id.clone());
        assert!(
            connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .unwrap_err()
                .contains("already reconnecting")
        );
        reconnect_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .expect_err("in-flight reconnect must report why it did nothing");
        assert_eq!(entry_hits.load(Ordering::Relaxed), 0);
        assert_eq!(main.url().unwrap().as_str(), url_without_w);
        state.devserver_connecting.lock().unwrap().remove(&synth_id);

        // A dropped reconnect future must release its connecting entry.
        *state.reconnect_timeout_for_test.lock().unwrap() =
            Some(std::time::Duration::from_millis(150));
        let timeout_error = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            reconnect_devserver_for_window_impl(app.handle(), &state, &main),
        )
        .await
        .expect("Reconnect must honor its own bound")
        .unwrap_err();
        assert!(timeout_error.contains("timed out"), "{timeout_error}");
        *state.reconnect_timeout_for_test.lock().unwrap() = None;
        assert_eq!(entry_hits.load(Ordering::Relaxed), 1);
        assert!(!state
            .devserver_connecting
            .lock()
            .unwrap()
            .contains(&synth_id));

        // Missing ?w= query param reconnects the devserver and returns main home.
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        mobile_auth::suspend_mobile(app.handle()).unwrap();
        assert_eq!(
            reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .unwrap(),
            MobileLeaveOutcome::stayed("launcher_unavailable")
        );
        assert_eq!(main.url().unwrap().as_str(), url_without_w);
        state.mobile_suspended.store(false, Ordering::Release);
        main.navigate(url_without_w.parse().unwrap()).unwrap();
        state.set_committed_url_for_test(Some(url_without_w.parse().unwrap()));
        close_preflight::record_native_vocabulary(&state, None);
        state.listeners_proved.store(true, Ordering::Release);
        assert_eq!(
            reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect("reconnect without ?w= returns home"),
            MobileLeaveOutcome::Navigated
        );
        assert!(entry_hits.load(Ordering::Relaxed) > 0);
        assert!(state.devservers.is_connected(&synth_id));
        assert!(same_page(&main.url().unwrap(), &home));

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn open_new_window_handles_control_plain_terminal_and_missing_or_unknown_w() {
        let minted = Arc::new(Mutex::new(Vec::<chan_server::CreateWindow>::new()));
        let minted_r = Arc::clone(&minted);
        let router = axum::Router::new().route(
            "/api/library/windows",
            axum::routing::post(
                move |axum::Json(req): axum::Json<chan_server::CreateWindow>| {
                    let minted = Arc::clone(&minted_r);
                    async move {
                        let idx = {
                            let mut guard = minted.lock().unwrap();
                            guard.push(req.clone());
                            guard.len()
                        };
                        let mut rec =
                            sample_remote_record("lib-1", &format!("w-new-{idx}"), req.kind);
                        rec.workspace_path = req.workspace_path;
                        rec.prefix = "/terminal".into();
                        axum::Json(rec)
                    }
                },
            )
            .get(|| async { axum::Json(Vec::<chan_server::WindowRecord>::new()) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-open-new");
        state.devservers.set(
            "gw:1".into(),
            devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: String::new(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );
        let mut ctrl_rec =
            sample_remote_record("lib-1", "w-ctrl", chan_server::WindowKind::Terminal);
        ctrl_rec.control = true;
        let term_rec = sample_remote_record("lib-1", "w-term", chan_server::WindowKind::Terminal);
        state.devserver_feed.register_windows(
            "gw:1".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                ctrl_rec, term_rec,
            ]))),
        );

        let app = tauri::test::mock_app();
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(
                format!("{origin}/terminal/index.html?w=w-ctrl&lib=lib-1")
                    .parse()
                    .unwrap(),
            ),
        )
        .build()
        .unwrap();

        for (start_url, expected_w) in [
            (
                format!("{origin}/terminal/index.html?w=w-ctrl&lib=lib-1"),
                "w-new-1",
            ),
            (
                format!("{origin}/terminal/index.html?w=w-term&lib=lib-1"),
                "w-new-2",
            ),
            (format!("{origin}/terminal/index.html?lib=lib-1"), "w-new-3"),
            (
                format!("{origin}/terminal/index.html?w=w-unknown&lib=lib-1"),
                "w-new-4",
            ),
        ] {
            main.navigate(start_url.parse().unwrap()).unwrap();
            open_new_window_impl(app.handle(), &state, &main)
                .await
                .unwrap();
            assert_eq!(
                query_map(&main.url().unwrap()).get("w").map(String::as_str),
                Some(expected_w)
            );
        }

        let requests = minted.lock().unwrap();
        assert_eq!(requests.len(), 4);
        for req in requests.iter() {
            assert_eq!(req.kind, chan_server::WindowKind::Terminal);
            assert_eq!(req.workspace_path, None);
        }

        server.abort();
    }

    #[tokio::test]
    async fn create_library_window_handles_terminal_and_missing_or_unknown_workspace_id() {
        let minted = Arc::new(Mutex::new(Vec::<chan_server::CreateWindow>::new()));
        let minted_r = Arc::clone(&minted);
        let router = axum::Router::new()
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(vec![chan_server::LauncherWorkspace {
                        workspace_id: "notes-1a2b".into(),
                        path: "/srv/notes".into(),
                        status: chan_server::WorkspaceStatus::Running,
                        error: None,
                        label: "notes".into(),
                        on: true,
                        library_id: Some("lib-1".into()),
                        devserver_id: None,
                        prefix: "notes-1a2b".into(),
                    }])
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::post(
                    move |axum::Json(req): axum::Json<chan_server::CreateWindow>| {
                        let minted = Arc::clone(&minted_r);
                        async move {
                            minted.lock().unwrap().push(req.clone());
                            let mut rec = sample_remote_record("lib-1", "w-term-1", req.kind);
                            rec.workspace_path = req.workspace_path;
                            rec.prefix = "/terminal".into();
                            axum::Json(rec)
                        }
                    },
                )
                .get(|| async { axum::Json(Vec::<chan_server::WindowRecord>::new()) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-create-branches");
        state.devservers.set(
            "gw:1".into(),
            devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: String::new(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );

        let app = tauri::test::mock_app();
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(
                format!("{origin}/notes-1a2b/index.html?w=w-1&lib=lib-1")
                    .parse()
                    .unwrap(),
            ),
        )
        .build()
        .unwrap();

        create_library_window_impl(
            app.handle(),
            &state,
            &main,
            chan_server::WindowKind::Terminal,
            None,
        )
        .await
        .unwrap();
        assert_eq!(minted.lock().unwrap().len(), 1);
        assert_eq!(
            minted.lock().unwrap()[0].kind,
            chan_server::WindowKind::Terminal
        );
        assert_eq!(minted.lock().unwrap()[0].workspace_path, None);
        assert_eq!(
            query_map(&main.url().unwrap()).get("w").map(String::as_str),
            Some("w-term-1")
        );

        let missing_err = create_library_window_impl(
            app.handle(),
            &state,
            &main,
            chan_server::WindowKind::Workspace,
            None,
        )
        .await
        .expect_err("workspace window without workspace_id must fail");
        assert!(
            missing_err.contains("needs a workspace id"),
            "{missing_err}"
        );

        let unknown_err = create_library_window_impl(
            app.handle(),
            &state,
            &main,
            chan_server::WindowKind::Workspace,
            Some("missing-ws".into()),
        )
        .await
        .expect_err("unknown workspace_id must propagate error");
        assert!(
            unknown_err.contains("no workspace missing-ws on this devserver"),
            "{unknown_err}"
        );
        assert_eq!(minted.lock().unwrap().len(), 1);

        server.abort();
    }

    #[tokio::test]
    async fn focus_library_window_already_open_visible_skips_visibility_and_falls_back_to_fetch() {
        let mut vis_rec =
            sample_remote_record("lib-1", "w-vis", chan_server::WindowKind::Workspace);
        vis_rec.hidden = false;
        let mut uncached_rec =
            sample_remote_record("lib-1", "w-uncached", chan_server::WindowKind::Terminal);
        uncached_rec.prefix = "/terminal".into();
        uncached_rec.hidden = false;

        let server_windows = vec![vis_rec.clone(), uncached_rec];
        let vis_hits = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
        let vis_r = Arc::clone(&vis_hits);

        let router = axum::Router::new()
            .route(
                "/api/library/windows",
                axum::routing::get(move || {
                    let windows = server_windows.clone();
                    async move { axum::Json(windows) }
                }),
            )
            .route(
                "/api/library/windows/{id}/visibility",
                axum::routing::post(
                    move |axum::extract::Path(id): axum::extract::Path<String>,
                          axum::Json(body): axum::Json<serde_json::Value>| {
                        let vis = Arc::clone(&vis_r);
                        async move {
                            let hidden = body["hidden"].as_bool().unwrap_or(false);
                            vis.lock().unwrap().push((id, hidden));
                            axum::http::StatusCode::NO_CONTENT
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-focus-branch");
        state.devservers.set(
            "gw:1".into(),
            devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: String::new(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );
        // Feed caches only w-vis; w-uncached is absent from devserver_feed.
        state.devserver_feed.register_windows(
            "gw:1".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                vis_rec,
            ]))),
        );

        let app = tauri::test::mock_app();
        let start_url = format!("{origin}/notes/index.html?w=w-vis&lib=lib-1");
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(start_url.parse().unwrap()),
        )
        .build()
        .unwrap();

        focus_library_window_impl(app.handle(), &state, &main, "w-vis".into())
            .await
            .unwrap();
        assert_eq!(main.url().unwrap().as_str(), start_url);
        assert!(
            vis_hits.lock().unwrap().is_empty(),
            "already-open non-hidden window must issue zero visibility POSTs"
        );

        focus_library_window_impl(app.handle(), &state, &main, "w-uncached".into())
            .await
            .unwrap();
        assert_eq!(
            query_map(&main.url().unwrap()).get("w").map(String::as_str),
            Some("w-uncached")
        );
        assert!(vis_hits.lock().unwrap().is_empty());

        server.abort();
    }

    #[tokio::test]
    async fn failed_reconnect_then_teardown_and_trust_revoke_clears_selected_wireguard_and_returns_home(
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};

        let reject_entry = Arc::new(AtomicBool::new(false));
        let peer_port_cell = Arc::new(std::sync::OnceLock::<u16>::new());
        let ds64 = "c".repeat(64);
        let owner_user_id = uuid::Uuid::from_u128(19);

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post({
                    let reject_entry = Arc::clone(&reject_entry);
                    let peer_port_cell = Arc::clone(&peer_port_cell);
                    let ds64 = ds64.clone();
                    move || {
                        let reject_entry = Arc::clone(&reject_entry);
                        let peer_port_cell = Arc::clone(&peer_port_cell);
                        let ds64 = ds64.clone();
                        async move {
                            if reject_entry.load(Ordering::Acquire) {
                                return axum::response::Response::builder()
                                    .status(axum::http::StatusCode::SERVICE_UNAVAILABLE)
                                    .body(axum::body::Body::empty())
                                    .unwrap();
                            }
                            let port = *peer_port_cell.get().expect("peer port set");
                            let proxy_origin =
                                format!("http://bob--cccccccccccc.p1.localtest.me:{port}");
                            let body = serde_json::json!({
                                "owner_user_id": owner_user_id,
                                "username": "bob",
                                "devserver_id": ds64,
                                "proxy_origin": proxy_origin,
                                "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                                "entry_credential": "entry-cred-teardown",
                            });
                            axum::response::Response::builder()
                                .status(axum::http::StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(body.to_string()))
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-td; Path=/; HttpOnly; Max-Age=120",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-td; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(|| async {
                    let mut rec = sample_remote_record(
                        "lib-td",
                        "w-td",
                        chan_server::WindowKind::Workspace,
                    );
                    rec.prefix = "/notes".into();
                    axum::Json(vec![rec])
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "color": "#445566" })) }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let axum_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(Arc::clone(&store)));
        let fabric = wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let gateway_id = "gw-td";
        let client_key = wireguard_keys::generate(dir.path(), gateway_id).unwrap();
        let peer =
            wireguard::tests::start_loopback_peer_forwarder(&client_key.public_key, axum_addr)
                .await;
        peer_port_cell.set(peer.http_port).unwrap();

        let identity_origin = format!("http://{axum_addr}");
        let proxy_apex = format!("http://localtest.me:{}", peer.http_port);
        let proxy_origin = format!(
            "http://bob--cccccccccccc.p1.localtest.me:{}",
            peer.http_port
        );

        let mut gw_cfg: config::Gateway = serde_json::from_value(serde_json::json!({
            "id": gateway_id,
            "url": identity_origin,
        }))
        .unwrap();
        gw_cfg.wireguard_public_key = Some(client_key.public_key.clone());
        gw_cfg.wireguard_enrolled_key = Some(client_key.public_key);
        gw_cfg.wireguard_key_file = Some(client_key.path.clone());
        gw_cfg.wireguard_enrollment = Some(config::WireguardEnrollment {
            key_file: client_key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![config::WireguardIngress {
                id: "p1".into(),
                endpoint: peer.endpoint.clone(),
                public_key: peer.public_key.clone(),
                hosts: vec![config::WireguardHost {
                    name: "*.p1.localtest.me".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            }],
        });
        let prepared = wireguard::prepare(&gw_cfg);
        gw_cfg.wireguard_protection = prepared.protection;
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw_cfg);
            guard.save(&cfg).unwrap();
        }
        config::set_native_trust(&state.store, gateway_id, owner_user_id, "bob", &ds64, true)
            .unwrap();
        wireguard::reconcile_saved(&state, gateway_id).unwrap();
        fabric.settled_gateway(gateway_id).await.unwrap();

        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: identity_origin.clone(),
                mobile_authorize_url: format!("{identity_origin}/mobile/authorize"),
                mobile_entry_url: format!("{identity_origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{identity_origin}/mobile/v1/devservers"),
                devserver_proxy_origin: proxy_apex,
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![gateway::RosterDevserver {
                owner_user_id,
                owner: "bob".into(),
                devserver_id: ds64.clone(),
                label: "shared-box".into(),
                online: true,
                shared: true,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-td".into(),
                secret: "secret-td".into(),
                label: "td".into(),
                expires_at: String::new(),
            },
        );
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(home.clone()),
        )
        .build()
        .unwrap();
        let synth_id = gateway::synthesized_row_id(gateway_id, "bob", &ds64);

        devserver::with_test_wireguard_http(fabric.proxy_client(), async {
            connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("initial rostered connect over WireGuard");
            let rec = state
                .devserver_feed
                .record_for_window_id("w-td")
                .expect("w-td in feed")
                .1;
            mobile_auth::mobile_open_existing_window_with_app(
                app.handle(),
                &state,
                &synth_id,
                &rec,
            )
            .await
            .expect("open existing window over WireGuard");
            assert_eq!(
                main.url().unwrap().origin().ascii_serialization(),
                proxy_origin
            );
            assert!(state.selected_wireguard_snapshot().is_some());
            close_preflight::record_native_vocabulary(&state, None);

            // Non-401 failure during reconnect removes state.devservers[synth_id] while keeping
            // selected_wireguard set so main stays on DisconnectOverlay.
            reject_entry.store(true, Ordering::Release);
            let err = reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect_err("503 entry must fail reconnect");
            assert!(!err.contains("sign-in is no longer valid"), "{err}");
            assert!(!state.devservers.is_connected(&synth_id));
            assert_eq!(
                main.url().unwrap().origin().ascii_serialization(),
                proxy_origin
            );
            assert!(state.selected_wireguard_snapshot().is_some());

            // Tearing down an unrelated devserver must leave synth_id selected on main.
            teardown_devserver_connection(app.handle(), &state, "gw-other:alice:deadbeef").await;
            assert!(state.selected_wireguard_snapshot().is_some());
            assert_eq!(
                main.url().unwrap().origin().ascii_serialization(),
                proxy_origin
            );

            // Revoking trust calls teardown_devserver_connection while state.devservers lacks synth_id;
            // stop_selected must still clear selected_wireguard and return main home.
            revoke_devserver_native_trust(app.handle(), &state, &synth_id)
                .await
                .expect("revoke_devserver_native_trust succeeds after failed reconnect");

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let cleared = state.selected_wireguard_snapshot().is_none();
                let at_home = main.url().is_ok_and(|u| same_page(&u, &home));
                if cleared && at_home {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "trust revocation after failed reconnect did not clear selected_wireguard ({cleared}) and return home ({at_home})"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }

            // Direct teardown_devserver_connection without a prior trust-revocation generation bump
            // must also stop a selected WireGuard page when state.devservers no longer holds id.
            let direct_url = format!("{proxy_origin}/notes/index.html?w=w-td&lib=lib-td");
            main.navigate(direct_url.parse().unwrap()).unwrap();
            wireguard::select_for_test(&state, &synth_id, &proxy_origin);
            assert!(state.selected_wireguard_snapshot().is_some());
            teardown_devserver_connection(app.handle(), &state, &synth_id).await;

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let cleared = state.selected_wireguard_snapshot().is_none();
                let at_home = main.url().is_ok_and(|u| same_page(&u, &home));
                if cleared && at_home {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "direct teardown after empty devservers did not clear selected_wireguard ({cleared}) and return home ({at_home})"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn failed_wireguard_navigate_preserves_last_remote_origin_for_reconnect_and_abandon() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let reject_entry = Arc::new(AtomicBool::new(false));
        let peer_port_cell = Arc::new(std::sync::OnceLock::<u16>::new());
        let ds64 = "e".repeat(64);
        let owner_user_id = uuid::Uuid::from_u128(23);

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post({
                    let reject_entry = Arc::clone(&reject_entry);
                    let peer_port_cell = Arc::clone(&peer_port_cell);
                    let ds64 = ds64.clone();
                    move || {
                        let reject_entry = Arc::clone(&reject_entry);
                        let peer_port_cell = Arc::clone(&peer_port_cell);
                        let ds64 = ds64.clone();
                        async move {
                            if reject_entry.load(Ordering::Acquire) {
                                return axum::response::Response::builder()
                                    .status(axum::http::StatusCode::SERVICE_UNAVAILABLE)
                                    .body(axum::body::Body::empty())
                                    .unwrap();
                            }
                            let port = *peer_port_cell.get().expect("peer port set");
                            let proxy_origin =
                                format!("http://bob--eeeeeeeeeeee.p1.localtest.me:{port}");
                            let body = serde_json::json!({
                                "owner_user_id": owner_user_id,
                                "username": "bob",
                                "devserver_id": ds64,
                                "proxy_origin": proxy_origin,
                                "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                                "entry_credential": "entry-cred-nav-err",
                            });
                            axum::response::Response::builder()
                                .status(axum::http::StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(body.to_string()))
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-nav; Path=/; HttpOnly; Max-Age=120",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-nav; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(|| async {
                    let mut rec = sample_remote_record(
                        "lib-nav",
                        "w-nav",
                        chan_server::WindowKind::Workspace,
                    );
                    rec.prefix = "/notes".into();
                    axum::Json(vec![rec])
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "color": "#112233" })) }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let axum_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(Arc::clone(&store)));
        let fabric = wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let gateway_id = "gw-nav";
        let client_key = wireguard_keys::generate(dir.path(), gateway_id).unwrap();
        let peer =
            wireguard::tests::start_loopback_peer_forwarder(&client_key.public_key, axum_addr)
                .await;
        peer_port_cell.set(peer.http_port).unwrap();

        let identity_origin = format!("http://{axum_addr}");
        let proxy_apex = format!("http://localtest.me:{}", peer.http_port);
        let proxy_origin = format!(
            "http://bob--eeeeeeeeeeee.p1.localtest.me:{}",
            peer.http_port
        );

        let mut gw_cfg: config::Gateway = serde_json::from_value(serde_json::json!({
            "id": gateway_id,
            "url": identity_origin,
        }))
        .unwrap();
        gw_cfg.wireguard_public_key = Some(client_key.public_key.clone());
        gw_cfg.wireguard_enrolled_key = Some(client_key.public_key);
        gw_cfg.wireguard_key_file = Some(client_key.path.clone());
        gw_cfg.wireguard_enrollment = Some(config::WireguardEnrollment {
            key_file: client_key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![config::WireguardIngress {
                id: "p1".into(),
                endpoint: peer.endpoint.clone(),
                public_key: peer.public_key.clone(),
                hosts: vec![config::WireguardHost {
                    name: "*.p1.localtest.me".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            }],
        });
        let prepared = wireguard::prepare(&gw_cfg);
        gw_cfg.wireguard_protection = prepared.protection;
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw_cfg);
            guard.save(&cfg).unwrap();
        }
        config::set_native_trust(&state.store, gateway_id, owner_user_id, "bob", &ds64, true)
            .unwrap();
        wireguard::reconcile_saved(&state, gateway_id).unwrap();
        fabric.settled_gateway(gateway_id).await.unwrap();

        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: identity_origin.clone(),
                mobile_authorize_url: format!("{identity_origin}/mobile/authorize"),
                mobile_entry_url: format!("{identity_origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{identity_origin}/mobile/v1/devservers"),
                devserver_proxy_origin: proxy_apex,
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![gateway::RosterDevserver {
                owner_user_id,
                owner: "bob".into(),
                devserver_id: ds64.clone(),
                label: "nav-box".into(),
                online: true,
                shared: true,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-nav".into(),
                secret: "secret-nav".into(),
                label: "nav".into(),
                expires_at: String::new(),
            },
        );
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(home.clone()),
        )
        .build()
        .unwrap();
        let synth_id = gateway::synthesized_row_id(gateway_id, "bob", &ds64);

        devserver::with_test_wireguard_http(fabric.proxy_client(), async {
            connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("initial rostered connect over WireGuard");
            let rec = state
                .devserver_feed
                .record_for_window_id("w-nav")
                .expect("w-nav in feed")
                .1;
            mobile_auth::mobile_open_existing_window_with_app(
                app.handle(),
                &state,
                &synth_id,
                &rec,
            )
            .await
            .expect("open existing window over WireGuard");
            // Keep main on a non-lib remote URL so resolution after reconnect drop relies on
            // last_remote_origin.
            let non_lib_remote: url::Url = format!("{proxy_origin}/notes/index.html?w=w-nav")
                .parse()
                .unwrap();
            main.navigate(non_lib_remote.clone()).unwrap();
            assert_eq!(
                state.last_remote_origin_snapshot(),
                Some((proxy_origin.clone(), synth_id.clone()))
            );
            assert!(state.selected_wireguard_snapshot().is_some());
            close_preflight::record_native_vocabulary(&state, None);

            // Simulate a background transition (fabric.suspend) racing wireguard::navigate
            // while main is already on the remote page.
            let conn = state.devservers.get(&synth_id).expect("connected conn");
            let stale_epoch = conn
                .gateway
                .as_ref()
                .unwrap()
                .begin_operation()
                .expect("epoch before suspend");
            fabric.suspend();
            let ticket = fabric.resume_ticket();
            let nav_err = wireguard::navigate(
                app.handle(),
                &state,
                &synth_id,
                &conn,
                main.clone(),
                format!("{proxy_origin}/notes/index.html?w=w-nav")
                    .parse()
                    .unwrap(),
                stale_epoch,
            )
            .await
            .expect_err("suspended fabric must fail wireguard::navigate check_epoch");
            assert!(
                nav_err.contains("crossed a background transition"),
                "{nav_err}"
            );
            assert_eq!(
                state.last_remote_origin_snapshot(),
                Some((proxy_origin.clone(), synth_id.clone())),
                "failed wireguard::navigate must preserve last_remote_origin while main stays on remote page"
            );
            assert!(state.selected_wireguard_snapshot().is_some());
            assert_eq!(main.url().unwrap(), non_lib_remote);

            // Resume fabric, then fail a subsequent reconnect with 503 (clearing state.devservers
            // and state.devserver_feed for synth_id).
            assert!(fabric.resume(ticket));
            wireguard::reconcile_saved(&state, gateway_id).unwrap();
            fabric.settled_gateway(gateway_id).await.unwrap();

            reject_entry.store(true, Ordering::Release);
            let reconn_err = reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect_err("503 entry must fail reconnect");
            assert!(!reconn_err.contains("sign-in is no longer valid"), "{reconn_err}");
            assert!(!state.devservers.is_connected(&synth_id));
            assert_eq!(
                resolve_devserver_id_for_window(&state, &main.url().unwrap()),
                Some(synth_id.clone()),
                "last_remote_origin must still resolve synth_id after failed reconnect"
            );
            assert!(state.selected_wireguard_snapshot().is_some());

            // abandon_devserver_for_window_impl must resolve synth_id, clear selected_wireguard
            // and last_remote_origin, and return main home.
            abandon_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect("abandon_devserver_for_window succeeds after failed navigate and reconnect");

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let cleared_wg = state.selected_wireguard_snapshot().is_none();
                let cleared_origin = state.last_remote_origin_snapshot().is_none();
                let at_home = main.url().is_ok_and(|u| same_page(&u, &home));
                if cleared_wg && cleared_origin && at_home {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "abandon did not clear selected_wireguard ({cleared_wg}), last_remote_origin ({cleared_origin}), and return home ({at_home})"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn suspended_rostered_poll_preserves_cached_rows_and_foreground_resume_resyncs_immediately(
    ) {
        use chan_server::{DevserverFeedSource, DevserverRegistry};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let fail_workspaces = Arc::new(AtomicBool::new(false));
        let hold_workspaces = Arc::new(AtomicBool::new(false));
        let entered_workspaces = Arc::new(tokio::sync::Notify::new());
        let release_workspaces = Arc::new(tokio::sync::Notify::new());
        let workspace_hits = Arc::new(AtomicUsize::new(0));

        let workspaces_store = Arc::new(Mutex::new(vec![chan_server::LauncherWorkspace {
            workspace_id: "notes-1a2b".into(),
            path: "/srv/notes".into(),
            status: chan_server::WorkspaceStatus::Running,
            error: None,
            label: "notes".into(),
            on: true,
            library_id: Some("lib-sleep".into()),
            devserver_id: None,
            prefix: "notes-1a2b".into(),
        }]));
        let windows_store = Arc::new(Mutex::new(vec![sample_remote_record(
            "lib-sleep",
            "w-1",
            chan_server::WindowKind::Workspace,
        )]));
        let tmux_store = Arc::new(Mutex::new(Vec::<chan_server::TmuxConnectionRecord>::new()));

        let ds64 = "e".repeat(64);
        let owner_user_id = uuid::Uuid::from_u128(11);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let identity_origin = format!("http://127.0.0.1:{}", addr.port());
        let proxy_apex = format!("http://localtest.me:{}", addr.port());
        let proxy_origin = format!("http://alice--eeeeeeeeeeee.p1.localtest.me:{}", addr.port());

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post({
                    let ds64 = ds64.clone();
                    let proxy_origin = proxy_origin.clone();
                    move || {
                        let ds64 = ds64.clone();
                        let proxy_origin = proxy_origin.clone();
                        async move {
                            axum::Json(serde_json::json!({
                                "owner_user_id": owner_user_id,
                                "username": "alice",
                                "devserver_id": ds64,
                                "proxy_origin": proxy_origin,
                                "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                                "entry_credential": "cred-sleep",
                            }))
                        }
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-sleep; Path=/; HttpOnly; Max-Age=120",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-sleep; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get({
                    let fail = Arc::clone(&fail_workspaces);
                    let hold = Arc::clone(&hold_workspaces);
                    let entered = Arc::clone(&entered_workspaces);
                    let release = Arc::clone(&release_workspaces);
                    let hits = Arc::clone(&workspace_hits);
                    let store = Arc::clone(&workspaces_store);
                    move || {
                        let fail = Arc::clone(&fail);
                        let hold = Arc::clone(&hold);
                        let entered = Arc::clone(&entered);
                        let release = Arc::clone(&release);
                        let hits = Arc::clone(&hits);
                        let store = Arc::clone(&store);
                        async move {
                            hits.fetch_add(1, Ordering::AcqRel);
                            if hold.load(Ordering::Acquire) {
                                let wait_release = release.notified();
                                tokio::pin!(wait_release);
                                wait_release.as_mut().enable();
                                entered.notify_waiters();
                                wait_release.await;
                            }
                            if fail.load(Ordering::Acquire) {
                                axum::response::Response::builder()
                                    .status(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
                                    .body(axum::body::Body::from("suspended upstream"))
                                    .unwrap()
                            } else {
                                axum::response::IntoResponse::into_response(axum::Json(
                                    store.lock().unwrap().clone(),
                                ))
                            }
                        }
                    }
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get({
                    let store = Arc::clone(&windows_store);
                    move || {
                        let store = Arc::clone(&store);
                        async move { axum::Json(store.lock().unwrap().clone()) }
                    }
                }),
            )
            .route(
                "/api/library/tmux",
                axum::routing::get({
                    let store = Arc::clone(&tmux_store);
                    move || {
                        let store = Arc::clone(&store);
                        async move { axum::Json(store.lock().unwrap().clone()) }
                    }
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "color": null })) }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let (_lib_home, notify) = install_test_embedded(&state).await;
        let gateway_id = "gw-sleep123";
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways.push(config::Gateway {
                id: gateway_id.into(),
                url: identity_origin.clone(),
                label: "Sleep Gateway".into(),
                enabled: true,
                added_at: 0,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_key_file: None,
                wireguard_pending_enrollment: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_protection: Default::default(),
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: identity_origin.clone(),
                mobile_authorize_url: format!("{identity_origin}/mobile/authorize"),
                mobile_entry_url: format!("{identity_origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{identity_origin}/mobile/v1/devservers"),
                devserver_proxy_origin: proxy_apex,
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![gateway::RosterDevserver {
                owner_user_id,
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "box".into(),
                online: true,
                shared: false,
                proxy_origin: Some(proxy_origin.clone()),
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-sleep".into(),
                secret: "secret-sleep".into(),
                label: "sleep".into(),
                expires_at: String::new(),
            },
        );
        let reg = config::DevserverConfigRegistry::new(
            Arc::clone(&state.store),
            Arc::clone(&state.devserver_remove_hook),
            Arc::clone(&state.devservers),
            Arc::clone(&state.devserver_connecting),
            Arc::clone(&state.devserver_feed),
            Arc::clone(&state.gateway_manager),
        );

        let app = runtime_capability::tests::mock_mobile_app();
        let synth_id = gateway::synthesized_row_id(gateway_id, "alice", &ds64);
        let loopback_fabric = wireguard::tests::fabric().await;
        devserver::with_test_wireguard_http(loopback_fabric.proxy_client(), async {
            connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("connect rostered devserver");
            tokio::task::yield_now().await;

            assert!(!state.devserver_feed.is_down(&synth_id));
            assert!(!reg.list()[0].rows_hidden);
            assert_eq!(state.devserver_feed.workspaces().len(), 1);
            assert_eq!(state.devserver_feed.windows().len(), 1);

            // 1. Pre-fetch suspension skips HTTP fetching and preserves cached rows.
            let hits_before_suspend = workspace_hits.load(Ordering::Acquire);
            fail_workspaces.store(true, Ordering::Release);
            gateway::set_roster_poll_suspended(&state, true);
            resync_rostered_devserver_polls(&state);
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(60), notify.notified())
                    .await
                    .is_err(),
                "suspended poll wakeup must not flip down or signal library change"
            );
            assert_eq!(
                workspace_hits.load(Ordering::Acquire),
                hits_before_suspend,
                "suspended poll must skip fetch_workspaces"
            );
            assert!(!state.devserver_feed.is_down(&synth_id));
            assert!(!reg.list()[0].rows_hidden);
            assert_eq!(state.devserver_feed.workspaces().len(), 1);
            assert_eq!(state.devserver_feed.windows().len(), 1);

            // 2. Mid-flight background transition ignores failure and keeps cached rows visible.
            gateway::set_roster_poll_suspended(&state, false);
            hold_workspaces.store(true, Ordering::Release);
            let wait_entered = entered_workspaces.notified();
            tokio::pin!(wait_entered);
            wait_entered.as_mut().enable();
            resync_rostered_devserver_polls(&state);
            tokio::time::timeout(std::time::Duration::from_secs(1), wait_entered)
                .await
                .expect("poll enters fetch_workspaces immediately on resync");
            gateway::set_roster_poll_suspended(&state, true);
            hold_workspaces.store(false, Ordering::Release);
            release_workspaces.notify_waiters();
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(80), notify.notified())
                    .await
                    .is_err(),
                "mid-flight background failure must not mark devserver down"
            );
            assert!(!state.devserver_feed.is_down(&synth_id));
            assert!(!reg.list()[0].rows_hidden);
            assert_eq!(state.devserver_feed.workspaces().len(), 1);
            assert_eq!(state.devserver_feed.windows().len(), 1);

            // 3. Genuine foreground outage marks down and sets rows_hidden.
            gateway::set_roster_poll_suspended(&state, false);
            let wait_down = notify.notified();
            tokio::pin!(wait_down);
            wait_down.as_mut().enable();
            resync_rostered_devserver_polls(&state);
            tokio::time::timeout(std::time::Duration::from_secs(1), wait_down)
                .await
                .expect("foreground outage notifies library change immediately");
            assert!(state.devserver_feed.is_down(&synth_id));
            assert!(reg.list()[0].rows_hidden);
            assert!(state.devserver_feed.workspaces().is_empty());

            // 4. complete_foreground_resume wakes poll immediately (< 1s vs 5s POLL),
            // clears is_down / rows_hidden, and refreshes workspaces, windows, and tmux.
            gateway::set_roster_poll_suspended(&state, true);
            fail_workspaces.store(false, Ordering::Release);
            workspaces_store
                .lock()
                .unwrap()
                .push(chan_server::LauncherWorkspace {
                    workspace_id: "docs-3c4d".into(),
                    path: "/srv/docs".into(),
                    status: chan_server::WorkspaceStatus::Running,
                    error: None,
                    label: "docs".into(),
                    on: true,
                    library_id: Some("lib-sleep".into()),
                    devserver_id: None,
                    prefix: "docs-3c4d".into(),
                });
            windows_store.lock().unwrap().push(sample_remote_record(
                "lib-sleep",
                "w-2",
                chan_server::WindowKind::Terminal,
            ));
            tmux_store
                .lock()
                .unwrap()
                .push(chan_server::TmuxConnectionRecord {
                    connection: "term/wake".into(),
                    library_id: "lib-sleep".into(),
                    origin: chan_server::TmuxOrigin {
                        program: "tmux".into(),
                        command: Some("tmux -CC".into()),
                        local: true,
                    },
                    version: "3.4".into(),
                    session: None,
                    windows: Vec::new(),
                    window_cap: 8,
                    errors: Vec::new(),
                    control_window: "w-ctrl".into(),
                });

            let wait_recovered = notify.notified();
            tokio::pin!(wait_recovered);
            wait_recovered.as_mut().enable();
            mobile_auth::complete_foreground_resume(app.handle(), &state, None).await;
            tokio::time::timeout(std::time::Duration::from_secs(1), wait_recovered)
                .await
                .expect("complete_foreground_resume must resync devserver poll without waiting 5s");

            assert!(!state.devserver_feed.is_down(&synth_id));
            assert!(!reg.list()[0].rows_hidden);
            assert_eq!(state.devserver_feed.workspaces().len(), 2);
            assert_eq!(state.devserver_feed.windows().len(), 2);
            assert_eq!(state.devserver_feed.tmux_connections().len(), 1);

            teardown_devserver_connection(app.handle(), &state, &synth_id).await;
        })
        .await;

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn rostered_devserver_window_feed_closes_watch_on_invalidation() {
        use axum::extract::ws::{Message as AxumWsMessage, WebSocketUpgrade};
        use chan_server::DevserverRegistry;

        let (watch_closed_tx, mut watch_closed_rx) = tokio::sync::mpsc::unbounded_channel();
        let (watch_open_tx, mut watch_open_rx) = tokio::sync::mpsc::unbounded_channel();
        let ds64 = "7".repeat(64);
        let owner_user_id = uuid::Uuid::from_u128(777);
        let peer_port_cell = Arc::new(std::sync::OnceLock::<u16>::new());

        let ds64_entry = ds64.clone();
        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post({
                    let peer_port_cell = Arc::clone(&peer_port_cell);
                    move || {
                        let port = *peer_port_cell.get().unwrap();
                        let ds64 = ds64_entry.clone();
                        let proxy_origin =
                            format!("http://alice--777777777777.p1.localtest.me:{port}");
                        async move {
                            axum::Json(serde_json::json!({
                                "owner_user_id": owner_user_id,
                                "username": "alice",
                                "devserver_id": ds64,
                                "proxy_origin": proxy_origin,
                                "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                                "entry_credential": "cred-health",
                            }))
                        }
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::http::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-health; Path=/; Max-Age=120; HttpOnly",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-health; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(|| async {
                    axum::Json(vec![sample_remote_record(
                        "lib-health",
                        "w-health",
                        chan_server::WindowKind::Terminal,
                    )])
                }),
            )
            .route(
                "/api/library/windows/watch",
                axum::routing::get({
                    let watch_closed_tx = watch_closed_tx.clone();
                    let watch_open_tx = watch_open_tx.clone();
                    move |headers: axum::http::HeaderMap, ws: WebSocketUpgrade| {
                        let watch_closed_tx = watch_closed_tx.clone();
                        let watch_open_tx = watch_open_tx.clone();
                        async move {
                            let cookie = headers
                                .get(axum::http::header::COOKIE)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_string();
                            assert!(cookie.contains("__Host-devserver_gate=gate-health"));
                            ws.on_upgrade(|mut socket| async move {
                                let _ = watch_open_tx.send(());
                                let win = sample_remote_record(
                                    "lib-health",
                                    "w-health",
                                    chan_server::WindowKind::Terminal,
                                );
                                let initial = serde_json::json!({
                                    "windows": [win],
                                    "tmux_connections": [],
                                })
                                .to_string();
                                if socket
                                    .send(AxumWsMessage::Text(initial.into()))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                                while let Some(Ok(msg)) = socket.recv().await {
                                    if let AxumWsMessage::Text(text) = msg {
                                        if text.as_str() == r#"{"type":"ping"}"#
                                            && socket
                                                .send(AxumWsMessage::Text(
                                                    r#"{"type":"pong"}"#.into(),
                                                ))
                                                .await
                                                .is_err()
                                        {
                                            return;
                                        }
                                    }
                                }
                                let _ = watch_closed_tx.send(());
                            })
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        peer_port_cell.set(addr.port()).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let gateway_id = "gw-health";
        let identity_origin = format!("http://id.p1.localtest.me:{}", addr.port());
        let proxy_apex = format!("http://localtest.me:{}", addr.port());
        {
            let mut guard = state.store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(
                serde_json::from_value(serde_json::json!({
                    "id": gateway_id,
                    "url": identity_origin,
                }))
                .unwrap(),
            );
            guard.save(&cfg).unwrap();
        }
        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: identity_origin.clone(),
                mobile_authorize_url: format!("{identity_origin}/mobile/authorize"),
                mobile_entry_url: format!("{identity_origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{identity_origin}/mobile/v1/devservers"),
                devserver_proxy_origin: proxy_apex,
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![gateway::RosterDevserver {
                owner_user_id,
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "health-box".into(),
                online: true,
                shared: false,
                proxy_origin: Some(format!(
                    "http://alice--777777777777.p1.localtest.me:{}",
                    addr.port()
                )),
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-health".into(),
                secret: "secret-health".into(),
                label: "health".into(),
                expires_at: String::new(),
            },
        );
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let reg = config::DevserverConfigRegistry::new(
            Arc::clone(&state.store),
            Arc::clone(&state.devserver_remove_hook),
            Arc::clone(&state.devservers),
            Arc::clone(&state.devserver_connecting),
            Arc::clone(&state.devserver_feed),
            Arc::clone(&state.gateway_manager),
        );

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main =
            tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::External(home))
                .build()
                .unwrap();
        let synth_id = gateway::synthesized_row_id(gateway_id, "alice", &ds64);
        let loopback_fabric = wireguard::tests::fabric().await;

        devserver::with_test_wireguard_http(loopback_fabric.proxy_client(), async {
            connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("connect rostered devserver");

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let rows = reg.list();
                if let Some(health) = rows[0].connection_health.as_ref() {
                    if health.face == chan_server::ConnectionFace::Healthy
                        && !health.samples.is_empty()
                    {
                        break;
                    }
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "rostered devserver did not reach Healthy with a sample: {:?}",
                    reg.list()[0].connection_health
                );
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }

            // Returning to Computers nudges an immediate ping without waiting out the 3 s cadence.
            mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let rows = reg.list();
                if rows[0]
                    .connection_health
                    .as_ref()
                    .is_some_and(|h| h.samples.len() >= 2 && h.samples.iter().all(Option::is_some))
                {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "navigate_main_to_launcher did not nudge a fresh ping: {:?}",
                    reg.list()[0].connection_health
                );
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }

            teardown_devserver_connection(app.handle(), &state, &synth_id).await;
            tokio::time::timeout(std::time::Duration::from_secs(2), watch_closed_rx.recv())
                .await
                .expect("plain teardown closes the watch socket")
                .expect("plain teardown watch socket closed signal");
            assert_eq!(reg.list()[0].connection_health, None);

            connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("reconnect before invalidation");
            tokio::time::timeout(std::time::Duration::from_secs(2), watch_open_rx.recv())
                .await
                .expect("first watch opened")
                .expect("first watch open signal");
            tokio::time::timeout(std::time::Duration::from_secs(2), watch_open_rx.recv())
                .await
                .expect("reconnected watch opened")
                .expect("reconnected watch open signal");
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            while reg.list()[0].connection_health.is_none() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "reconnected health did not appear"
                );
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }

            state.bump_native_policy_generation(&synth_id);
            wireguard::invalidate_native(
                app.handle(),
                &state,
                gateway_id,
                wireguard::RouteChange::PolicyChanged,
            );
            tokio::time::timeout(std::time::Duration::from_secs(2), watch_closed_rx.recv())
                .await
                .expect("invalidation closes the watch socket")
                .expect("watch socket closed signal");
            assert_eq!(reg.list()[0].connection_health, None);
        })
        .await;

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn request_close_window_discards_remote_window_and_returns_to_launcher() {
        let deleted = Arc::new(Mutex::new(Vec::<String>::new()));
        let deleted_h = Arc::clone(&deleted);
        let windows = Arc::new(Mutex::new(vec![sample_remote_record(
            "lib-close",
            "w-close-1",
            chan_server::WindowKind::Workspace,
        )]));
        let windows_get = Arc::clone(&windows);
        let windows_del = Arc::clone(&windows);
        let fail_delete = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_delete_h = Arc::clone(&fail_delete);

        let router = axum::Router::new()
            .route(
                "/api/library/windows",
                axum::routing::get(move || {
                    let list = windows_get.lock().unwrap().clone();
                    async move { axum::Json(list) }
                }),
            )
            .route(
                "/api/library/windows/{id}",
                axum::routing::delete(
                    move |axum::extract::Path(id): axum::extract::Path<String>| {
                        let deleted = Arc::clone(&deleted_h);
                        let windows = Arc::clone(&windows_del);
                        let fail = fail_delete_h.load(std::sync::atomic::Ordering::SeqCst);
                        async move {
                            deleted.lock().unwrap().push(id.clone());
                            if fail {
                                return axum::http::StatusCode::INTERNAL_SERVER_ERROR;
                            }
                            windows.lock().unwrap().retain(|w| w.window_id != id);
                            axum::http::StatusCode::NO_CONTENT
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let exact_origin = format!("http://127.0.0.1:{}", addr.port());
        let gateway = devserver::GatewayConn::new(
            exact_origin.clone(),
            format!("{exact_origin}/mobile/v1/devserver/entry"),
            exact_origin.clone(),
            "pat-close".into(),
        );
        gateway.seed_fresh_session_for_test("csrf-close");
        let conn = devserver::DevserverConn {
            https: false,
            host: "127.0.0.1".into(),
            port: addr.port(),
            token: "tok-close".into(),
            name: "close-box".into(),
            gateway: Some(Box::new(gateway)),
        };
        state.devservers.set("gw:close".into(), conn.clone());
        state
            .devserver_feed
            .register_windows("gw:close".into(), Arc::new(Mutex::new(Default::default())));
        refresh_devserver_windows(&state, "gw:close", &conn)
            .await
            .unwrap();
        assert!(state
            .devserver_feed
            .record_for_window_id("w-close-1")
            .is_some());

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());

        assert_eq!(close_window_refusal(), None);

        // No-op when already on the loopback launcher.
        request_close_window_impl(&main, &state).await.unwrap();
        assert!(deleted.lock().unwrap().is_empty());

        // Remote window close deletes the window on the devserver, refreshes the feed,
        // clears WireGuard/remote tracking, and returns main to the loopback launcher.
        let remote_url = format!("{exact_origin}/notes/index.html?w=w-close-1&lib=lib-close");
        main.navigate(remote_url.parse().unwrap()).unwrap();
        state.set_committed_url_for_test(Some(remote_url.parse().unwrap()));
        wireguard::select_for_test(&state, "gw:close", &exact_origin);
        state
            .set_committed_last_remote_origin(Some((exact_origin.clone(), "gw:close".to_string())));

        assert_eq!(
            request_close_window_impl(&main, &state).await.unwrap(),
            MobileLeaveOutcome::Navigated
        );
        assert_eq!(deleted.lock().unwrap().as_slice(), ["w-close-1"]);
        assert!(state
            .devserver_feed
            .record_for_window_id("w-close-1")
            .is_none());
        assert!(same_page(&main.url().unwrap(), &home));
        assert!(state.selected_wireguard_snapshot().is_none());
        assert!(state.last_remote_origin_snapshot().is_none());

        // A page with no connected origin cannot use its library hint to
        // discard a window owned by a second, connected devserver.
        windows.lock().unwrap().push(sample_remote_record(
            "lib-foreign",
            "w-foreign",
            chan_server::WindowKind::Workspace,
        ));
        let foreign_origin = format!("http://localhost:{}", addr.port());
        let foreign_gateway = devserver::GatewayConn::new(
            foreign_origin.clone(),
            format!("{foreign_origin}/mobile/v1/devserver/entry"),
            foreign_origin,
            "pat-foreign".into(),
        );
        foreign_gateway.seed_fresh_session_for_test("csrf-foreign");
        let mut foreign_conn = conn.clone();
        foreign_conn.gateway = Some(Box::new(foreign_gateway));
        state
            .devservers
            .set("gw:foreign".into(), foreign_conn.clone());
        state.devserver_feed.register_windows(
            "gw:foreign".into(),
            Arc::new(Mutex::new(Default::default())),
        );
        refresh_devserver_windows(&state, "gw:foreign", &foreign_conn)
            .await
            .unwrap();
        assert!(state
            .devserver_feed
            .record_for_window_id("w-foreign")
            .is_some());
        let foreign_page: url::Url =
            "https://unconnected.example/notes?w=w-foreign&lib=lib-foreign"
                .parse()
                .unwrap();
        main.navigate(foreign_page.clone()).unwrap();
        state.set_committed_url_for_test(Some(foreign_page));
        assert_eq!(
            request_close_window_impl(&main, &state).await.unwrap(),
            MobileLeaveOutcome::Navigated
        );
        assert_eq!(deleted.lock().unwrap().as_slice(), ["w-close-1"]);
        assert!(state
            .devserver_feed
            .record_for_window_id("w-foreign")
            .is_some());
        assert!(same_page(&main.url().unwrap(), &home));

        // A failed discard of a window owned by this page's feed still
        // returns to Computers, leaving that feed entry intact and queuing an
        // explicit error notice for the launcher.
        windows.lock().unwrap().push(sample_remote_record(
            "lib-close",
            "w-offline",
            chan_server::WindowKind::Workspace,
        ));
        refresh_devserver_windows(&state, "gw:close", &conn)
            .await
            .unwrap();
        fail_delete.store(true, std::sync::atomic::Ordering::SeqCst);
        let offline_url = format!("{exact_origin}/notes/index.html?w=w-offline&lib=lib-close");
        main.navigate(offline_url.parse().unwrap()).unwrap();
        state.set_committed_url_for_test(Some(offline_url.parse().unwrap()));
        assert_eq!(
            request_close_window_impl(&main, &state).await.unwrap(),
            MobileLeaveOutcome::Navigated
        );
        assert_eq!(
            deleted.lock().unwrap().as_slice(),
            ["w-close-1", "w-offline"]
        );
        assert!(same_page(&main.url().unwrap(), &home));

        server.abort();
    }

    /// A devserver on loopback answering the direct connect's requests, the
    /// health probe unauthenticated and the rest only to `Bearer tok`.
    async fn fake_direct_devserver(
        protocol: u32,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        fake_direct_devserver_accepting(protocol, Arc::new(Mutex::new("tok".to_string()))).await
    }

    /// A fake direct devserver whose bearer token is `accepted`, which the
    /// test can change to play a rotation.
    async fn fake_direct_devserver_accepting(
        protocol: u32,
        accepted: Arc<Mutex<String>>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        use axum::http::{HeaderMap, StatusCode};
        let authed = move |headers: &HeaderMap| -> Result<(), StatusCode> {
            let expected = format!("Bearer {}", accepted.lock().unwrap());
            match headers.get(axum::http::header::AUTHORIZATION) {
                Some(value) if value == expected.as_str() => Ok(()),
                _ => Err(StatusCode::UNAUTHORIZED),
            }
        };
        let router = axum::Router::new()
            .route(
                "/api/devserver/info",
                axum::routing::get(move |headers: HeaderMap| async move {
                    assert!(
                        headers.get(axum::http::header::AUTHORIZATION).is_none(),
                        "the health probe goes out before the token"
                    );
                    axum::Json(serde_json::json!({
                        "devserver_version": "0.0.0",
                        "protocol": protocol,
                        "host_label": "devbox",
                        "library_id": "lib-0123456789abcdef",
                        "os": "linux",
                        "pretty_name": "Debian GNU/Linux 13",
                    }))
                }),
            )
            .route(
                "/api/devserver/workspaces",
                axum::routing::get({
                    let authed = authed.clone();
                    move |headers: HeaderMap| async move {
                        authed(&headers)?;
                        Ok::<_, StatusCode>(axum::Json(serde_json::json!([{
                            "prefix": "/notes-1a2b",
                            "path": "/home/dev/notes",
                            "label": "notes",
                            "on": true,
                            "token": "ws-tok",
                        }])))
                    }
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get({
                    let authed = authed.clone();
                    move |headers: HeaderMap| async move {
                        authed(&headers)?;
                        Ok::<_, StatusCode>(axum::Json(serde_json::json!([])))
                    }
                }),
            )
            .route(
                "/api/library/tmux",
                axum::routing::get({
                    let authed = authed.clone();
                    move |headers: HeaderMap| async move {
                        authed(&headers)?;
                        Ok::<_, StatusCode>(axum::Json(serde_json::json!([])))
                    }
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get({
                    let authed = authed.clone();
                    move |headers: HeaderMap| async move {
                        authed(&headers)?;
                        Ok::<_, StatusCode>(axum::Json(serde_json::json!({ "color": "#336699" })))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (addr, task)
    }

    /// Let the connects of `state` reach the fake devserver, which a host
    /// test can serve only over plain http on this machine.
    fn admit_loopback_direct(state: &AppState) {
        state
            .admit_loopback_direct_for_test
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Save a direct devserver row at `url` as the registry and a start leave
    /// it: a non-empty `token` in the platform store, the row only flagged.
    /// The id is fresh, since the host tests share one platform store.
    fn save_direct_devserver(state: &AppState, url: &str, token: &str) -> String {
        let id = format!("direct-{}", uuid::Uuid::new_v4());
        if !token.is_empty() {
            auth::store_direct_token(&id, token).unwrap();
        }
        let mut store = state.store.lock().unwrap();
        let mut cfg = store.get().unwrap();
        cfg.devservers.push(config::Devserver {
            id: id.clone(),
            url: url.into(),
            script: String::new(),
            label: String::new(),
            token: String::new(),
            token_stored: !token.is_empty(),
            added_at: 0,
            auto_hide_control: false,
            gateway_owner: None,
            gateway_devserver_id: None,
        });
        store.save(&cfg).unwrap();
        id
    }

    #[tokio::test]
    async fn direct_devserver_connects_at_its_saved_address() {
        use chan_server::DevserverFeedSource;
        let (_dir, state) = test_state();
        let (addr, server) =
            fake_direct_devserver(chan_server::devserver_api::DEVSERVER_API_PROTOCOL).await;
        let id = save_direct_devserver(&state, &format!("http://{addr}"), "tok");
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();

        connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .expect("a direct devserver connects");

        let conn = state.devservers.get(&id).expect("connected");
        assert!(conn.gateway.is_none());
        assert_eq!(conn.name, "devbox", "the health probe names the devserver");
        assert_eq!(
            state.devserver_feed.library_id_of(&id).as_deref(),
            Some("lib-0123456789abcdef")
        );
        let workspaces = state.devserver_feed.workspaces();
        assert_eq!(workspaces.len(), 1);
        assert!(!state.devserver_connecting.lock().unwrap().contains(&id));
        assert_eq!(
            state
                .devservers
                .entry_for_origin(&format!("http://{addr}"))
                .map(|(id, _)| id),
            Some(id.clone()),
            "native commands from its pages find this connection"
        );
        assert_eq!(
            runtime_capability::mint_exact_origin_grant(app.handle(), &format!("http://{addr}")),
            Ok(true),
            "a plain-http devserver's pages were granted native commands at connect"
        );

        teardown_devserver_connection(app.handle(), &state, &id).await;
        assert!(state.devservers.get(&id).is_none());
        server.abort();
    }

    #[tokio::test]
    async fn a_direct_devserver_disconnected_mid_connect_stays_disconnected() {
        let (_dir, state) = test_state();
        let (addr, server) =
            fake_direct_devserver(chan_server::devserver_api::DEVSERVER_API_PROTOCOL).await;
        let id = save_direct_devserver(&state, &format!("http://{addr}"), "tok");
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *state.connect_before_commit.lock().unwrap() =
            Some((Arc::clone(&entered), Arc::clone(&release)));
        let connecting = tokio::spawn(connect_devserver(
            app.handle().clone(),
            Arc::clone(&state),
            id.clone(),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(30), entered.notified())
            .await
            .expect("the connect reached its commit");

        disconnect_devserver(app.handle(), &state, &id).await;
        release.notify_one();

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), connecting)
            .await
            .expect("the connect settled")
            .expect("the connect did not panic");
        assert!(
            outcome.is_err(),
            "a connect overtaken by a disconnect must not commit"
        );
        assert!(!state.devservers.is_connected(&id));
        assert!(state.devservers.get(&id).is_none());
        assert!(!state.devserver_connecting.lock().unwrap().contains(&id));
        server.abort();
    }

    #[tokio::test]
    async fn direct_devserver_refuses_without_a_token_or_a_matching_protocol() {
        let (_dir, state) = test_state();
        let (addr, server) =
            fake_direct_devserver(chan_server::devserver_api::DEVSERVER_API_PROTOCOL + 1).await;
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();

        let id = save_direct_devserver(&state, &format!("http://{addr}"), "");
        let err = connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .unwrap_err();
        assert!(err.contains("has no token"), "{err}");
        assert!(state.devservers.get(&id).is_none());

        {
            auth::store_direct_token(&id, "tok").unwrap();
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.devservers[0].token_stored = true;
            store.save(&cfg).unwrap();
        }
        let err = connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .unwrap_err();
        assert!(err.contains("management protocol"), "{err}");
        assert!(state.devservers.get(&id).is_none());
        assert!(!state.devserver_connecting.lock().unwrap().contains(&id));
        server.abort();
    }

    /// A connect reads a row's token from the platform store; the config
    /// file only flags it.
    #[tokio::test]
    async fn a_direct_devserver_connects_with_the_token_in_the_platform_store() {
        let (dir, state) = test_state();
        let accepted = Arc::new(Mutex::new("tok_from_store".to_string()));
        let (addr, server) = fake_direct_devserver_accepting(
            chan_server::devserver_api::DEVSERVER_API_PROTOCOL,
            accepted,
        )
        .await;
        let id = save_direct_devserver(&state, &format!("http://{addr}"), "tok_from_store");
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();

        connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .expect("a direct devserver connects");

        assert_eq!(auth::direct_token_ops_for_test(&id), ["store", "load"]);
        assert_eq!(
            state.devservers.get(&id).expect("connected").token,
            "tok_from_store"
        );
        let config = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert!(!config.contains("tok_from_store"));
        teardown_devserver_connection(app.handle(), &state, &id).await;
        server.abort();
    }

    /// A row flagged as having its token in the platform store, which holds
    /// none, is refused as having no token and loses the flag, so the
    /// launcher stops reporting a token it cannot send.
    #[tokio::test]
    async fn a_direct_devserver_whose_stored_token_is_gone_is_refused_and_loses_the_flag() {
        let (_dir, state) = test_state();
        let (addr, server) =
            fake_direct_devserver(chan_server::devserver_api::DEVSERVER_API_PROTOCOL).await;
        let id = save_direct_devserver(&state, &format!("http://{addr}"), "tok");
        auth::clear_direct_token(&id).unwrap();
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();

        let err = connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .unwrap_err();

        assert!(err.contains("has no token"), "{err}");
        assert!(state.devservers.get(&id).is_none());
        let cfg = state.store.lock().unwrap().get().unwrap();
        assert!(!cfg.devservers[0].token_stored, "the flag is dropped");
        server.abort();
    }

    /// A platform store that fails to read refuses the connect without
    /// naming the store's error, and keeps the flag for a later try.
    #[tokio::test]
    async fn a_direct_devserver_whose_token_load_fails_is_refused_and_keeps_the_flag() {
        let (_dir, state) = test_state();
        let (addr, server) =
            fake_direct_devserver(chan_server::devserver_api::DEVSERVER_API_PROTOCOL).await;
        let id = save_direct_devserver(&state, &format!("http://{addr}"), "tok");
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();
        let failure = auth::fail_direct_token_for_test(&id, "load");

        let err = connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .unwrap_err();
        drop(failure);

        assert_eq!(err, "devserver token unavailable");
        assert!(state.devservers.get(&id).is_none());
        let cfg = state.store.lock().unwrap().get().unwrap();
        assert!(cfg.devservers[0].token_stored, "the flag is kept");
        assert_eq!(
            auth::load_direct_token(&id).unwrap().as_deref(),
            Some("tok")
        );
        server.abort();
    }

    /// A connect that starts while an edit holds the registry's write lock
    /// reads the row only once the edit is done, so it connects with the
    /// token the edit stored and keeps the flag.
    #[tokio::test]
    async fn a_connect_during_an_edit_reads_the_row_after_it() {
        let (_dir, state) = test_state();
        let accepted = Arc::new(Mutex::new("tok_edit_after".to_string()));
        let (addr, server) = fake_direct_devserver_accepting(
            chan_server::devserver_api::DEVSERVER_API_PROTOCOL,
            accepted,
        )
        .await;
        let id = save_direct_devserver(&state, &format!("http://{addr}"), "tok_edit_gone");
        auth::clear_direct_token(&id).unwrap();
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();
        let (loaded, load_seen) = std::sync::mpsc::channel();
        let _hook = auth::after_direct_token_load_for_test(&id, move || {
            let _ = loaded.send(());
        });
        // The edit holds the write lock from before the connect starts until
        // it has stored a token and flagged the row. A connect that read the
        // token inside the edit would let it go on at once.
        let writes = state.store.lock().unwrap().direct_token_writes();
        let (held, edit_holds) = std::sync::mpsc::channel();
        let edit = std::thread::spawn({
            let state = Arc::clone(&state);
            let id = id.clone();
            move || {
                let _edit_holds_writes = writes.lock().unwrap();
                held.send(()).unwrap();
                let _ = load_seen.recv_timeout(std::time::Duration::from_millis(500));
                auth::store_direct_token(&id, "tok_edit_after").unwrap();
                let mut store = state.store.lock().unwrap();
                let mut cfg = store.get().unwrap();
                cfg.devservers[0].token_stored = true;
                store.save(&cfg).unwrap();
            }
        });
        edit_holds.recv().unwrap();

        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone()),
        )
        .await
        .expect("the connect settled")
        .expect("the connect sends the edit's token");
        edit.join().unwrap();

        assert_eq!(
            auth::direct_token_ops_for_test(&id),
            ["store", "clear", "store", "load"],
            "the one read follows the edit's store write"
        );
        assert_eq!(
            state.devservers.get(&id).expect("connected").token,
            "tok_edit_after"
        );
        let cfg = state.store.lock().unwrap().get().unwrap();
        assert!(cfg.devservers[0].token_stored, "the flag is kept");
        teardown_devserver_connection(app.handle(), &state, &id).await;
        server.abort();
    }

    /// The one token read runs under the registry's write lock, so no edit
    /// lands between it and the row's address or the flag's drop, and
    /// without the config lock, so no config reader waits on the platform
    /// store.
    #[tokio::test]
    async fn the_token_read_holds_the_write_lock_and_not_the_config_lock() {
        let (_dir, state) = test_state();
        let (addr, server) =
            fake_direct_devserver(chan_server::devserver_api::DEVSERVER_API_PROTOCOL).await;
        let id = save_direct_devserver(&state, &format!("http://{addr}"), "tok_one_read");
        auth::clear_direct_token(&id).unwrap();
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();
        let writes = state.store.lock().unwrap().direct_token_writes();
        let locks: Arc<Mutex<Vec<(bool, bool)>>> = Arc::default();
        let _hook = auth::after_direct_token_load_for_test(&id, {
            let store = Arc::clone(&state.store);
            let locks = Arc::clone(&locks);
            move || {
                let writes_held =
                    matches!(writes.try_lock(), Err(std::sync::TryLockError::WouldBlock));
                let store_free = store.try_lock().is_ok();
                locks.lock().unwrap().push((writes_held, store_free));
            }
        });

        let err = connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .unwrap_err();

        assert!(err.contains("has no token"), "{err}");
        assert_eq!(
            *locks.lock().unwrap(),
            [(true, true)],
            "(write lock held, config lock free) at the one read"
        );
        let cfg = state.store.lock().unwrap().get().unwrap();
        assert!(!cfg.devservers[0].token_stored, "the flag is dropped");
        server.abort();
    }

    /// An edit moving a row to another origin with a new token, started the
    /// moment a connect finds the row's token missing, lands once the
    /// connect is done with the row: the old address never gets the new
    /// token, and the moved row keeps its flag and its token. Both addresses
    /// accept only the new token, so the old one connecting is the leak.
    #[tokio::test]
    async fn an_origin_moving_edit_after_a_connect_found_no_token_never_reaches_the_old_address() {
        use chan_server::DevserverRegistry as _;
        let (_dir, state) = test_state();
        let new_token = Arc::new(Mutex::new("tok_late_new".to_string()));
        let (old_addr, old_server) = fake_direct_devserver_accepting(
            chan_server::devserver_api::DEVSERVER_API_PROTOCOL,
            Arc::clone(&new_token),
        )
        .await;
        let (new_addr, new_server) = fake_direct_devserver_accepting(
            chan_server::devserver_api::DEVSERVER_API_PROTOCOL,
            new_token,
        )
        .await;
        let (old_url, new_url) = (format!("http://{old_addr}"), format!("http://{new_addr}"));
        let id = save_direct_devserver(&state, &old_url, "tok_late_old");
        auth::clear_direct_token(&id).unwrap();
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();
        let reg = Arc::new(config::DevserverConfigRegistry::new(
            Arc::clone(&state.store),
            Arc::clone(&state.devserver_remove_hook),
            Arc::clone(&state.devservers),
            Arc::clone(&state.devserver_connecting),
            Arc::clone(&state.devserver_feed),
            Arc::clone(&state.gateway_manager),
        ));
        type Edit = std::thread::JoinHandle<Result<Option<chan_server::DevserverEntry>, String>>;
        let edit: Arc<Mutex<Option<Edit>>> = Arc::default();
        let writes = state.store.lock().unwrap().direct_token_writes();
        let _hook = auth::after_direct_token_load_for_test(&id, {
            let (reg, id, new_url, edit) = (
                Arc::clone(&reg),
                id.clone(),
                new_url.clone(),
                Arc::clone(&edit),
            );
            move || {
                let mut edit = edit.lock().unwrap();
                if edit.is_some() {
                    return;
                }
                // The edit runs as soon as the write lock lets it: now, when
                // the connect reads without it, else once the connect is done.
                let connect_holds_writes =
                    matches!(writes.try_lock(), Err(std::sync::TryLockError::WouldBlock));
                let (done, finished) = std::sync::mpsc::channel();
                let (reg, id, url) = (Arc::clone(&reg), id.clone(), new_url.clone());
                *edit = Some(std::thread::spawn(move || {
                    let outcome = reg.update(
                        &id,
                        chan_server::DevserverInput {
                            url: Some(url),
                            token: Some("tok_late_new".into()),
                            ..Default::default()
                        },
                    );
                    let _ = done.send(());
                    outcome
                }));
                if !connect_holds_writes {
                    finished.recv().unwrap();
                }
            }
        });

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone()),
        )
        .await
        .expect("the connect settled");
        let edit = edit
            .lock()
            .unwrap()
            .take()
            .expect("the connect read the token");
        let moved = edit.join().unwrap().expect("update").expect("found");

        assert!(
            state.devservers.entry_for_origin(&old_url).is_none(),
            "the old address took the new token"
        );
        let err = outcome.unwrap_err();
        assert!(err.contains("has no token"), "{err}");
        assert!(moved.has_token);
        let cfg = state.store.lock().unwrap().get().unwrap();
        assert!(cfg.devservers[0].url.starts_with(&new_url));
        assert!(
            cfg.devservers[0].token_stored,
            "the moved row keeps its flag"
        );
        assert_eq!(
            auth::load_direct_token(&id).unwrap().as_deref(),
            Some("tok_late_new")
        );
        old_server.abort();
        new_server.abort();
    }

    /// A connect that starts while an edit moving the row to another origin
    /// has stored the new origin's token, but not yet saved the new address,
    /// waits for the edit and connects to the new address with that token;
    /// the old address never gets it. Both addresses accept only the new
    /// token, so the old one connecting is the leak.
    #[tokio::test]
    async fn a_connect_during_an_origin_moving_edit_never_sends_the_new_token_to_the_old_address() {
        use chan_server::DevserverRegistry as _;
        use std::sync::mpsc;

        /// A platform store for the edit's thread that writes a token where
        /// the connect reads it, says so, and holds the edit's store call
        /// until the connect has read the token, or for a second when the
        /// connect cannot read inside the edit.
        struct HeldStore {
            stored: mpsc::Sender<()>,
            release: Mutex<mpsc::Receiver<()>>,
        }
        impl platform::MobilePlatform for HeldStore {
            fn client_label_prefix(&self) -> &'static str {
                "held"
            }
            fn build_id(&self) -> &'static str {
                "held"
            }
            fn install_webview_proxy(&self, _: &crate::ProxyClient) -> Result<(), String> {
                unreachable!("the edit only stores a token")
            }
            fn install_cookies(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: Option<wireguard::AccessGuard>,
            ) -> Result<(), String> {
                unreachable!("the edit only stores a token")
            }
            fn stop_webview_loading(&self, _: &str) -> Result<(), String> {
                unreachable!("the edit only stores a token")
            }
            fn start_signin(
                &self,
                _: &str,
                _: &str,
                _: Arc<gateway::GatewayAttempt>,
                _: tokio::sync::watch::Receiver<bool>,
            ) -> Result<(), String> {
                unreachable!("the edit only stores a token")
            }
            fn load_pat(&self, _: &str) -> Result<Option<auth::StoredPat>, String> {
                unreachable!("the edit only stores a token")
            }
            fn store_pat(&self, account: &str, pat: &auth::StoredPat) -> Result<(), String> {
                // A thread without this platform writes the shared store.
                let id = account.strip_prefix("direct:").unwrap().to_string();
                let secret = pat.secret.clone();
                std::thread::spawn(move || auth::store_direct_token(&id, &secret))
                    .join()
                    .unwrap()?;
                self.stored.send(()).unwrap();
                let _ = self
                    .release
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(1));
                Ok(())
            }
            fn clear_pat(&self, _: &str) -> Result<(), String> {
                unreachable!("the edit only stores a token")
            }
        }

        let (_dir, state) = test_state();
        let new_token = Arc::new(Mutex::new("tok_moving_new".to_string()));
        let (old_addr, old_server) = fake_direct_devserver_accepting(
            chan_server::devserver_api::DEVSERVER_API_PROTOCOL,
            Arc::clone(&new_token),
        )
        .await;
        let (new_addr, new_server) = fake_direct_devserver_accepting(
            chan_server::devserver_api::DEVSERVER_API_PROTOCOL,
            new_token,
        )
        .await;
        let (old_url, new_url) = (format!("http://{old_addr}"), format!("http://{new_addr}"));
        let id = save_direct_devserver(&state, &old_url, "tok_moving_old");
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();
        let reg = Arc::new(config::DevserverConfigRegistry::new(
            Arc::clone(&state.store),
            Arc::clone(&state.devserver_remove_hook),
            Arc::clone(&state.devservers),
            Arc::clone(&state.devserver_connecting),
            Arc::clone(&state.devserver_feed),
            Arc::clone(&state.gateway_manager),
        ));
        let (release, released) = mpsc::channel();
        let _hook = auth::after_direct_token_load_for_test(&id, move || {
            let _ = release.send(());
        });
        let (stored, edit_stored) = mpsc::channel();
        let held = Arc::new(HeldStore {
            stored,
            release: Mutex::new(released),
        });
        let edit = std::thread::spawn({
            let (reg, id, new_url) = (Arc::clone(&reg), id.clone(), new_url.clone());
            move || {
                platform::with_test_platform(held, || {
                    reg.update(
                        &id,
                        chan_server::DevserverInput {
                            url: Some(new_url),
                            token: Some("tok_moving_new".into()),
                            ..Default::default()
                        },
                    )
                })
            }
        });
        edit_stored.recv().unwrap();

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone()),
        )
        .await
        .expect("the connect settled");
        let moved = edit.join().unwrap().expect("update").expect("found");

        assert!(
            state.devservers.entry_for_origin(&old_url).is_none(),
            "the old address took the new token"
        );
        outcome.expect("the connect sends the new token to the new address");
        assert!(moved.has_token);
        assert_eq!(
            state
                .devservers
                .entry_for_origin(&new_url)
                .map(|(id, _)| id),
            Some(id.clone())
        );
        teardown_devserver_connection(app.handle(), &state, &id).await;
        old_server.abort();
        new_server.abort();
    }

    /// An edit moving a row to another origin with a new token, whose save
    /// fails before it replaces the file, leaves the row at its old address
    /// without that token, so a connect sends it nowhere. The old address
    /// accepts only the new token, so it connecting is the leak.
    #[tokio::test]
    async fn an_origin_moving_edit_whose_save_fails_leaves_no_token_for_the_old_address() {
        use chan_server::DevserverRegistry as _;
        let (_dir, state) = test_state();
        let (old_addr, old_server) = fake_direct_devserver_accepting(
            chan_server::devserver_api::DEVSERVER_API_PROTOCOL,
            Arc::new(Mutex::new("tok_unsaved_new".to_string())),
        )
        .await;
        let old_url = format!("http://{old_addr}");
        let id = save_direct_devserver(&state, &old_url, "tok_unsaved_old");
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();
        let reg = config::DevserverConfigRegistry::new(
            Arc::clone(&state.store),
            Arc::clone(&state.devserver_remove_hook),
            Arc::clone(&state.devservers),
            Arc::clone(&state.devserver_connecting),
            Arc::clone(&state.devserver_feed),
            Arc::clone(&state.gateway_manager),
        );
        state.store.lock().unwrap().fail_save_for_test(false, 0);
        let err = reg
            .update(
                &id,
                chan_server::DevserverInput {
                    url: Some("https://other.example.com:8787".into()),
                    token: Some("tok_unsaved_new".into()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(err.contains("injected config save failure"), "{err}");
        assert_eq!(
            state.store.lock().unwrap().get().unwrap().devservers[0].url,
            old_url,
            "the row stays at its old address"
        );
        assert!(
            auth::load_direct_token(&id).unwrap().is_none(),
            "the new token was left for the old address"
        );

        let err = connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .unwrap_err();

        assert!(
            state.devservers.entry_for_origin(&old_url).is_none(),
            "the old address took the new token"
        );
        assert!(err.contains("has no token"), "{err}");
        old_server.abort();
    }

    /// A row whose token a start could not move still connects with the
    /// token in the config, without asking the platform store.
    #[tokio::test]
    async fn an_unmigrated_direct_devserver_still_connects_with_its_legacy_token() {
        let (_dir, state) = test_state();
        let (addr, server) =
            fake_direct_devserver(chan_server::devserver_api::DEVSERVER_API_PROTOCOL).await;
        let id = save_direct_devserver(&state, &format!("http://{addr}"), "");
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.devservers[0].token = "tok".into();
            store.save(&cfg).unwrap();
        }
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();

        connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .expect("a direct devserver connects");

        assert!(auth::direct_token_ops_for_test(&id).is_empty());
        assert_eq!(state.devservers.get(&id).expect("connected").token, "tok");
        teardown_devserver_connection(app.handle(), &state, &id).await;
        server.abort();
    }

    /// A connect refuses a direct address that is this phone or plain http
    /// before it sends anything.
    #[tokio::test]
    async fn a_direct_devserver_on_this_phone_or_plain_http_is_refused_at_connect() {
        let (_dir, state) = test_state();
        let (addr, server) =
            fake_direct_devserver(chan_server::devserver_api::DEVSERVER_API_PROTOCOL).await;
        let app = runtime_capability::tests::mock_mobile_app();

        for (url, expected) in [
            (format!("http://{addr}"), "is this phone"),
            (
                format!("https://localhost:{}", addr.port()),
                "is this phone",
            ),
            ("http://100.101.102.103:8787".to_string(), "over https only"),
        ] {
            let id = save_direct_devserver(&state, &url, "tok");
            let err = connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
                .await
                .unwrap_err();
            assert!(
                err.contains(expected) && err.contains("tailscale serve --bg "),
                "{url}: {err}"
            );
            assert!(state.devservers.get(&id).is_none(), "{url}");
            assert!(
                !state.devserver_connecting.lock().unwrap().contains(&id),
                "{url}"
            );
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.devservers.clear();
            store.save(&cfg).unwrap();
        }
        server.abort();
    }

    /// A connect whose token the devserver refuses says so, and how to get
    /// the current one, instead of a bare HTTP 401.
    #[tokio::test]
    async fn a_direct_devserver_that_rejects_the_token_names_the_cause_at_connect() {
        let (_dir, state) = test_state();
        let (addr, server) =
            fake_direct_devserver(chan_server::devserver_api::DEVSERVER_API_PROTOCOL).await;
        let id = save_direct_devserver(&state, &format!("http://{addr}"), "stale");
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();

        let err = connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .unwrap_err();
        assert!(
            err.contains(devserver::DIRECT_TOKEN_REJECTED)
                && err.contains("chan devserver rotate-token")
                && err.contains("chan devserver status --url"),
            "{err}"
        );
        assert!(state.devservers.get(&id).is_none());
        server.abort();
    }

    /// When a connected direct devserver starts refusing the token, as it
    /// does once the token rotates, the poll fires the rejected-token hook
    /// once with the message and stops polling with the dead token.
    #[tokio::test]
    async fn a_rotated_token_fires_the_rejection_hook_once_and_stops_the_direct_poll() {
        let (_dir, state) = test_state();
        let accepted = Arc::new(Mutex::new("tok".to_string()));
        let (addr, server) = fake_direct_devserver_accepting(
            chan_server::devserver_api::DEVSERVER_API_PROTOCOL,
            Arc::clone(&accepted),
        )
        .await;
        let id = save_direct_devserver(&state, &format!("http://{addr}"), "tok");
        admit_loopback_direct(&state);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, String)>();
        assert!(state
            .devserver_token_rejected_hook
            .set(Arc::new(move |id: &str, message: &str| {
                let _ = tx.send((id.to_string(), message.to_string()));
            }))
            .is_ok());
        let app = runtime_capability::tests::mock_mobile_app();
        connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .expect("a direct devserver connects");

        *accepted.lock().unwrap() = "rotated".to_string();
        let processed = state.devserver_poll_processed.notified();
        tokio::pin!(processed);
        processed.as_mut().enable();
        state.devserver_poll_resync.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), processed)
            .await
            .expect("the poll processed the refusal");
        let (fired_id, message) = rx.try_recv().expect("the rejected-token hook fired");
        assert_eq!(fired_id, id);
        assert!(devserver::is_direct_token_rejection(&message), "{message}");
        assert!(state.devserver_feed.is_down(&id));

        // The poll has stopped: another resync brings no second refusal.
        state.devserver_poll_resync.notify_one();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), rx.recv())
                .await
                .is_err(),
            "the poll kept going with the rejected token"
        );
        server.abort();
    }

    /// The boot's rejected-token hook tells the person, naming the row, and
    /// disconnects it; on the launcher the notice shows at once.
    #[tokio::test]
    async fn rejecting_a_direct_devserver_token_tells_the_person_and_disconnects_the_row() {
        let (_dir, state) = test_state();
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        state.set_committed_url_for_test(Some(home.clone()));
        let (addr, server) =
            fake_direct_devserver(chan_server::devserver_api::DEVSERVER_API_PROTOCOL).await;
        let id = save_direct_devserver(&state, &format!("http://{addr}"), "tok");
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();
        // The launcher shows and its delivery script has run.
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();
        connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .expect("a direct devserver connects");
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        app.listen(gateway::LAUNCHER_NOTICE, move |event| {
            let _ = tx.send(event.payload().to_string());
        });

        reject_direct_devserver_token(
            app.handle(),
            &state,
            &id,
            "the devserver rejected this phone's token, test",
        )
        .await;

        let payload = rx.try_recv().expect("rejected-token notice emitted");
        let notice: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(notice["kind"], "error");
        assert_eq!(notice["source"]["type"], "devserver");
        assert_eq!(notice["source"]["id"], id.as_str());
        // Named as the launcher names the row: host:port, with no label.
        assert_eq!(notice["source"]["label"], addr.to_string());
        assert_eq!(notice["title"], "Devserver token rejected");
        assert_eq!(
            notice["message"],
            "the devserver rejected this phone's token, test"
        );
        assert!(state.pending_notices.lock().unwrap().is_empty());
        assert!(
            state.devservers.get(&id).is_none(),
            "the row is still connected"
        );
        server.abort();
    }

    /// A page other than the launcher has no notice listener, so a notice
    /// raised while one shows waits, one per row, for the launcher to load;
    /// a row removed in the meantime gets none.
    #[tokio::test]
    async fn a_rejected_token_notice_waits_for_the_launcher_while_a_page_shows() {
        let (_dir, state) = test_state();
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let page: url::Url = "https://box.tail1234.ts.net/notes/index.html?w=w-1"
            .parse()
            .unwrap();
        state.set_committed_url_for_test(Some(page.clone()));
        let id = save_direct_devserver(&state, "https://box.tail1234.ts.net", "tok");
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.devservers[0].label = "Build box".into();
            store.save(&cfg).unwrap();
        }
        let app = tauri::test::mock_app();
        let main =
            tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::External(page))
                .build()
                .unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        app.listen(gateway::LAUNCHER_NOTICE, move |event| {
            let _ = tx.send(event.payload().to_string());
        });

        reject_direct_devserver_token(app.handle(), &state, &id, "first").await;
        reject_direct_devserver_token(app.handle(), &state, &id, "second").await;
        reject_direct_devserver_token(app.handle(), &state, "removed-row", "gone").await;
        assert!(rx.try_recv().is_err(), "a page has no notice listener");
        assert_eq!(state.pending_notices.lock().unwrap().len(), 1);
        assert!(
            mobile_deliver_pending_show_card_impl(
                app.handle(),
                &main,
                &state,
                current_page(&state)
            )
            .is_err(),
            "delivery waits for the launcher page"
        );
        assert_eq!(state.pending_notices.lock().unwrap().len(), 1);

        main.navigate(home).unwrap();
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();
        let notice: serde_json::Value =
            serde_json::from_str(&rx.try_recv().expect("the waiting notice")).unwrap();
        assert_eq!(notice["source"]["id"], id.as_str());
        assert_eq!(notice["source"]["label"], "Build box");
        assert_eq!(notice["message"], "second");
        assert!(rx.try_recv().is_err(), "one notice per row");
        assert!(state.pending_notices.lock().unwrap().is_empty());
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();
        assert!(rx.try_recv().is_err(), "delivered once");
    }

    /// A notice is emitted only to a launcher that is current and has proven
    /// its listener. One raised while the launcher reloads, as the way back
    /// to Computers does after a wake, waits for the new page's delivery; a
    /// late delivery from the page being replaced takes nothing.
    #[tokio::test]
    async fn a_notice_raised_while_the_launcher_loads_waits_for_its_listener() {
        let (_dir, state) = test_state();
        let library_home = tempfile::tempdir().unwrap();
        let embedded = embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(library_home.path().join("library.toml")).unwrap(),
        )
        .await;
        let _ = state.embedded.set(embedded);
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        app.listen(gateway::LAUNCHER_NOTICE, move |event| {
            let _ = tx.send(event.payload().to_string());
        });
        let notice = |message: &str| {
            gateway::LauncherNotice::new("error", "devserver", message, "", "t", message)
        };
        let delivered = |rx: &std::sync::mpsc::Receiver<String>| -> Vec<String> {
            rx.try_iter()
                .map(|payload| {
                    let notice: serde_json::Value = serde_json::from_str(&payload).unwrap();
                    notice["message"].as_str().unwrap().to_string()
                })
                .collect()
        };

        notify_launcher(app.handle(), &state, notice("before the launcher loaded"));
        on_main_page_load(main.as_ref(), tauri::webview::PageLoadEvent::Started, &home);
        on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &home,
        );
        assert!(delivered(&rx).is_empty(), "no delivery has run yet");
        let first = *state.delivery_evals.lock().unwrap().last().unwrap();
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, first).unwrap();
        assert_eq!(delivered(&rx), ["before the launcher loaded"]);
        notify_launcher(app.handle(), &state, notice("while it listens"));
        assert_eq!(delivered(&rx), ["while it listens"]);

        state.set_defer_mock_commit_for_test(true);
        mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
        notify_launcher(app.handle(), &state, notice("while it reloads"));
        assert!(
            delivered(&rx).is_empty(),
            "the reloading launcher has no listener"
        );
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, first).unwrap();
        assert!(
            delivered(&rx).is_empty(),
            "the replaced page's late delivery takes nothing"
        );
        on_main_page_load(main.as_ref(), tauri::webview::PageLoadEvent::Started, &home);
        on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &home,
        );
        let second = *state.delivery_evals.lock().unwrap().last().unwrap();
        assert_ne!(second, first);
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, second).unwrap();
        assert_eq!(delivered(&rx), ["while it reloads"]);
        assert!(state.pending_notices.lock().unwrap().is_empty());
    }

    /// A load that finishes after a native navigation's dispatch and before
    /// the next load starts belongs to the page being replaced: a launcher
    /// that finishes late, or Android's Finished for a load it dropped. It
    /// gets no delivery script, so what waits stays for the new launcher.
    #[tokio::test]
    async fn an_outgoing_launchers_late_finish_takes_no_delivery() {
        let (_dir, state) = test_state();
        let library_home = tempfile::tempdir().unwrap();
        let embedded = embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(library_home.path().join("library.toml")).unwrap(),
        )
        .await;
        let _ = state.embedded.set(embedded);
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        app.listen(gateway::LAUNCHER_NOTICE, move |event| {
            let _ = tx.send(event.payload().to_string());
        });
        on_main_page_load(main.as_ref(), tauri::webview::PageLoadEvent::Started, &home);
        on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &home,
        );
        let first = *state.delivery_evals.lock().unwrap().last().unwrap();
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, first).unwrap();

        state.set_defer_mock_commit_for_test(true);
        mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
        notify_launcher(
            app.handle(),
            &state,
            gateway::LauncherNotice::new("error", "devserver", "row", "", "t", "while it reloads"),
        );
        on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &home,
        );
        assert_eq!(
            *state.delivery_evals.lock().unwrap(),
            vec![first],
            "the outgoing launcher gets no delivery script"
        );
        assert!(rx.try_recv().is_err());

        on_main_page_load(main.as_ref(), tauri::webview::PageLoadEvent::Started, &home);
        on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &home,
        );
        let second = *state.delivery_evals.lock().unwrap().last().unwrap();
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, second).unwrap();
        let notice: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(notice["message"], "while it reloads");
    }

    /// No more notices wait than the launcher shows at once, so a flush on
    /// its load evicts none of them.
    #[test]
    fn waiting_notices_fit_the_launchers_ring() {
        const NOTICES_TS: &str =
            include_str!("../../../web/packages/launcher/src/state/notices.svelte.ts");
        let ring = NOTICES_TS
            .split_once("const MAX_NOTICES = ")
            .and_then(|(_, rest)| rest.split_once(';'))
            .map(|(n, _)| n.trim().parse::<usize>().unwrap())
            .expect("the launcher's MAX_NOTICES");
        assert_eq!(PENDING_NOTICES_MAX, ring);
    }

    /// A release build of either phone app offers no WebView inspection.
    /// tauri-runtime-wry enables inspection in a release build only through
    /// tauri's `devtools` feature, so no manifest a phone build reads asks
    /// for it outside test dependencies: the workspace's, the shared crate's
    /// and each app's. Debug builds stay inspectable without it.
    #[test]
    fn no_phone_build_asks_tauri_for_devtools() {
        for (name, manifest) in [
            ("Cargo.toml", include_str!("../../../Cargo.toml")),
            ("mobile/common/Cargo.toml", include_str!("../Cargo.toml")),
            (
                "mobile/ios/Cargo.toml",
                include_str!("../../ios/Cargo.toml"),
            ),
            (
                "mobile/android/Cargo.toml",
                include_str!("../../android/Cargo.toml"),
            ),
        ] {
            let mut section = "";
            for line in manifest.lines().map(str::trim) {
                if line.starts_with('[') {
                    section = line;
                    continue;
                }
                if line.starts_with('#') || section.ends_with("dev-dependencies]") {
                    continue;
                }
                assert!(
                    !line.contains("devtools"),
                    "{name} asks for devtools under {section}: {line}"
                );
            }
        }
    }

    /// The launcher keeps the newest notices that wait for it.
    #[tokio::test]
    async fn waiting_launcher_notices_keep_the_newest() {
        let (_dir, state) = test_state();
        let app = tauri::test::mock_app();
        for n in 0..PENDING_NOTICES_MAX + 2 {
            notify_launcher(
                app.handle(),
                &state,
                gateway::LauncherNotice::new(
                    "error",
                    "devserver",
                    &format!("row-{n}"),
                    "",
                    "t",
                    "m",
                ),
            );
        }
        let pending = state.pending_notices.lock().unwrap();
        let ids: Vec<&str> = pending.iter().map(|notice| notice.source_id()).collect();
        let expected: Vec<String> = (2..PENDING_NOTICES_MAX + 2)
            .map(|n| format!("row-{n}"))
            .collect();
        assert_eq!(ids, expected.iter().map(String::as_str).collect::<Vec<_>>());
    }

    /// An https address on another machine earns its pages the native
    /// commands; any other direct address earns nothing.
    #[test]
    fn a_direct_devserver_over_https_on_another_machine_is_granted_native_commands() {
        let app = runtime_capability::tests::mock_mobile_app();
        let accepted =
            devserver::direct_conn("https://grant-test.tail1234.ts.net:8443", "tok").unwrap();
        grant_direct_origin(app.handle(), &accepted).unwrap();
        assert_eq!(
            runtime_capability::mint_exact_origin_grant(
                app.handle(),
                "https://grant-test.tail1234.ts.net:8443"
            ),
            Ok(false),
            "an accepted address was not granted its native commands"
        );
        for url in [
            "http://100.101.102.103:8787",
            "https://localhost:8443",
            "http://127.0.0.1:8787",
        ] {
            let refused = devserver::direct_conn(url, "tok").unwrap();
            grant_direct_origin(app.handle(), &refused).unwrap();
            assert_eq!(
                runtime_capability::mint_exact_origin_grant(
                    app.handle(),
                    &devserver::conn_base_origin(&refused)
                ),
                Ok(true),
                "{url} was granted native commands"
            );
        }
    }

    fn clean_preflight_report(
        request_id: &str,
        document_id: &str,
        decision: &str,
        edit_revision: u64,
    ) -> close_preflight::ClosePreflightReport {
        serde_json::from_value(serde_json::json!({
            "requestId": request_id,
            "documentId": document_id,
            "phase": "done",
            "windowTitle": "Notes",
            "decision": decision,
            "documentEditRevision": edit_revision,
            "unconfirmedCount": 0,
            "allCopiesStored": true,
            "tabs": [],
        }))
        .unwrap()
    }

    fn prepared_commit_for_test(
        state: &AppState,
        operation_id: &str,
        document_id: &str,
        short_lease_disarmed: bool,
    ) -> close_preflight::PreparedMobileCommit {
        close_preflight::PreparedMobileCommit {
            operation_id: operation_id.to_string(),
            request_id: format!("req-{operation_id}"),
            document_id: document_id.to_string(),
            committed_gen: state.committed_gen(),
            native_incarnation: state.native_incarnation(),
            short_lease_disarmed,
            status: close_preflight::FinalizeStatus::FrozenOk,
            backstop_commit_deadline: std::time::Instant::now()
                + std::time::Duration::from_secs(60),
            verified_targets: Vec::new(),
        }
    }

    #[tokio::test]
    async fn ios_uncommitted_watch_keeps_equal_url_reload_frozen_and_reverts_query_switch() {
        let (_dir, state) = test_state();
        let _ = state
            .platform
            .set(Arc::new(platform::FakePlatform::default()));
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let origin = "https://reload-watch.example";
        let url_w1: url::Url = format!("{origin}/notes?w=w1#top").parse().unwrap();
        let url_w2: url::Url = format!("{origin}/notes?w=w2").parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", url_w1.as_str());
        state.set_committed_url_for_test(Some(url_w1.clone()));
        let mut finalize_rx = state.close_preflight.tap_finalize_events();

        // Part A: equal-target reload must stay pending across poll ticks and
        // fail only when the departure bound expires.
        *state.uncommitted_check_every_for_test.lock().unwrap() =
            Some(std::time::Duration::from_millis(15));
        *state.uncommitted_bound_for_test.lock().unwrap() =
            Some(std::time::Duration::from_millis(120));
        let prepared = prepared_commit_for_test(&state, "op-reload", "doc-w1", true);
        navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            url_w1.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                prepared_commit: Some(prepared),
                ..Default::default()
            },
        )
        .unwrap();
        // Drain the informational commit_point event.
        let commit_point = finalize_rx.recv().await.unwrap();
        assert_eq!(
            commit_point.action,
            close_preflight::FinalizeAction::CommitPoint
        );

        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert!(
            state.has_pending_navigation(),
            "equal-target reload must stay pending past multiple poll ticks"
        );
        assert!(
            finalize_rx.try_recv().is_err(),
            "equal-target reload must not dispatch resume_and_restore while pending"
        );

        // Once the departure bound expires, the pending reload fails and
        // dispatches resume_and_restore.
        let restore = tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
            .await
            .expect("expiry dispatches resume_and_restore")
            .unwrap();
        assert_eq!(
            restore.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        assert_eq!(restore.operation_id, "op-reload");
        assert!(!state.has_pending_navigation());

        // Part B: a ?w=-only switch stays pending while the WebView shows w2
        // and reverts cleanly if the WebView returns to outgoing w1.
        *state.uncommitted_bound_for_test.lock().unwrap() = Some(std::time::Duration::from_secs(5));
        let prepared_switch = prepared_commit_for_test(&state, "op-switch", "doc-w1", true);
        navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            url_w2.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                prepared_commit: Some(prepared_switch),
                ..Default::default()
            },
        )
        .unwrap();
        let cp = finalize_rx.recv().await.unwrap();
        assert_eq!(cp.action, close_preflight::FinalizeAction::CommitPoint);

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            state.has_pending_navigation(),
            "query-only switch to w2 must remain pending"
        );
        assert!(finalize_rx.try_recv().is_err());

        // Simulate provisional navigation reverting to outgoing w1.
        main.navigate(url_w1.clone()).unwrap();
        let revert_restore =
            tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
                .await
                .expect("provisional revert dispatches resume_and_restore")
                .unwrap();
        assert_eq!(
            revert_restore.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        assert_eq!(revert_restore.operation_id, "op-switch");
        assert!(!state.has_pending_navigation());
        assert_eq!(state.committed_url(), Some(url_w1));
    }

    #[tokio::test]
    async fn request_close_window_vetoes_send_zero_delete_and_unproved_launcher_stays_on_page() {
        use std::sync::atomic::AtomicUsize;

        let delete_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits_r = Arc::clone(&delete_hits);
        let router = axum::Router::new().route(
            "/api/library/windows/{wid}",
            axum::routing::delete(move || {
                let hits = Arc::clone(&delete_hits_r);
                async move {
                    hits.fetch_add(1, Ordering::AcqRel);
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let origin = format!("http://{addr}");

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        state.devservers.set(
            "dev-close".into(),
            devserver::direct_conn(&origin, "tok").unwrap(),
        );
        state.devserver_feed.register_windows(
            "dev-close".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                sample_remote_record("lib-close", "w-close", chan_server::WindowKind::Workspace),
            ]))),
        );
        let remote_url: url::Url = format!("{origin}/notes?w=w-close&lib=lib-close")
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url.clone()));
        close_preflight::close_preflight_register_impl(&state, "doc-close".into(), 1, true, None)
            .unwrap();

        // Case 1: unproved launcher returns launcher_unavailable without
        // navigating to computers_unavailable_url() and without DELETE.
        state.listeners_proved.store(false, Ordering::Release);
        state.mobile_suspended.store(true, Ordering::Release);
        {
            let mut preflight_rx = state.close_preflight.tap_preflight_events();
            let state_responder = Arc::clone(&state);
            let responder = tokio::spawn(async move {
                let ev = preflight_rx.recv().await.unwrap();
                close_preflight::close_preflight_ack_impl(
                    &state_responder,
                    &ev.request_id,
                    "doc-close",
                )
                .unwrap();
                close_preflight::close_preflight_report_impl(
                    &state_responder,
                    clean_preflight_report(&ev.request_id, "doc-close", "clean", 1),
                )
                .unwrap();
            });
            let outcome = request_close_window_impl(&main, &state).await.unwrap();
            responder.await.unwrap();
            assert_eq!(
                outcome,
                close_preflight::MobileLeaveOutcome::stayed("launcher_unavailable")
            );
            assert_eq!(main.url().unwrap(), remote_url);
            assert_ne!(main.url().unwrap(), computers_unavailable_url());
            assert_eq!(delete_hits.load(Ordering::Acquire), 0);
        }

        // Restore proved launcher for freeze_and_verify veto cases.
        state.mobile_suspended.store(false, Ordering::Release);
        state.listeners_proved.store(true, Ordering::Release);
        state.cancel_listener_recovery();

        // Case 2: freeze_and_verify Stale and CopyUnavailable vetoes send zero DELETE.
        for (status, expected_reason) in [
            (close_preflight::FinalizeStatus::Stale, "stale"),
            (
                close_preflight::FinalizeStatus::CopyUnavailable,
                "copy_unavailable",
            ),
        ] {
            let mut preflight_rx = state.close_preflight.tap_preflight_events();
            let mut finalize_rx = state.close_preflight.tap_finalize_events();
            let state_responder = Arc::clone(&state);
            let responder = tokio::spawn(async move {
                let ev = preflight_rx.recv().await.unwrap();
                close_preflight::close_preflight_ack_impl(
                    &state_responder,
                    &ev.request_id,
                    "doc-close",
                )
                .unwrap();
                close_preflight::close_preflight_report_impl(
                    &state_responder,
                    clean_preflight_report(&ev.request_id, "doc-close", "clean", 2),
                )
                .unwrap();
                let fin = finalize_rx.recv().await.unwrap();
                assert_eq!(fin.action, close_preflight::FinalizeAction::FreezeAndVerify);
                assert_eq!(
                    fin.report_request_id.as_deref(),
                    Some(ev.request_id.as_str()),
                    "the freeze names the report it acts on"
                );
                close_preflight::close_preflight_finalized_impl(
                    &state_responder,
                    close_preflight::ClosePreflightFinalized {
                        operation_id: fin.operation_id,
                        request_id: fin.request_id,
                        document_id: "doc-close".into(),
                        status,
                        short_lease_disarmed: false,
                        verified_targets: Vec::new(),
                        updated_report: None,
                        reasons: vec!["veto".into()],
                    },
                )
                .unwrap();
            });
            let outcome = request_close_window_impl(&main, &state).await.unwrap();
            responder.await.unwrap();
            assert_eq!(
                outcome,
                close_preflight::MobileLeaveOutcome::stayed(expected_reason)
            );
            assert_eq!(main.url().unwrap(), remote_url);
            assert_eq!(delete_hits.load(Ordering::Acquire), 0);
        }

        // Case 3: freeze_and_verify NewlyProtected sends Resume, re-runs preflight, and
        // honours user Cancel with zero DELETE.
        {
            let mut preflight_rx = state.close_preflight.tap_preflight_events();
            let mut finalize_rx = state.close_preflight.tap_finalize_events();
            let state_responder = Arc::clone(&state);
            let responder = tokio::spawn(async move {
                let ev1 = preflight_rx.recv().await.unwrap();
                close_preflight::close_preflight_ack_impl(
                    &state_responder,
                    &ev1.request_id,
                    "doc-close",
                )
                .unwrap();
                close_preflight::close_preflight_report_impl(
                    &state_responder,
                    clean_preflight_report(&ev1.request_id, "doc-close", "clean", 3),
                )
                .unwrap();
                let fin = finalize_rx.recv().await.unwrap();
                assert_eq!(
                    fin.report_request_id.as_deref(),
                    Some(ev1.request_id.as_str())
                );
                close_preflight::close_preflight_finalized_impl(
                    &state_responder,
                    close_preflight::ClosePreflightFinalized {
                        operation_id: fin.operation_id,
                        request_id: fin.request_id,
                        document_id: "doc-close".into(),
                        status: close_preflight::FinalizeStatus::NewlyProtected,
                        short_lease_disarmed: false,
                        verified_targets: Vec::new(),
                        updated_report: None,
                        reasons: vec!["new-edit".into()],
                    },
                )
                .unwrap();
                let resume = finalize_rx.recv().await.unwrap();
                assert_eq!(resume.action, close_preflight::FinalizeAction::Resume);
                assert_eq!(resume.report_request_id, None);
                let ev2 = preflight_rx.recv().await.unwrap();
                close_preflight::close_preflight_ack_impl(
                    &state_responder,
                    &ev2.request_id,
                    "doc-close",
                )
                .unwrap();
                close_preflight::close_preflight_report_impl(
                    &state_responder,
                    clean_preflight_report(&ev2.request_id, "doc-close", "cancel", 4),
                )
                .unwrap();
            });
            let outcome = request_close_window_impl(&main, &state).await.unwrap();
            responder.await.unwrap();
            assert_eq!(
                outcome,
                close_preflight::MobileLeaveOutcome::stayed("user_cancelled")
            );
            assert_eq!(main.url().unwrap(), remote_url);
            assert_eq!(delete_hits.load(Ordering::Acquire), 0);
        }

        server.abort();
    }

    #[tokio::test]
    async fn request_close_window_post_departure_delete_uses_current_conn_and_notifies_on_timeout_or_error(
    ) {
        use std::sync::atomic::AtomicUsize;

        let seen_auth = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let seen_auth_r = Arc::clone(&seen_auth);
        let delete_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits_r = Arc::clone(&delete_hits);
        let router = axum::Router::new().route(
            "/api/library/windows/{wid}",
            axum::routing::delete(move |headers: axum::http::HeaderMap| {
                let seen_auth = Arc::clone(&seen_auth_r);
                let hits = Arc::clone(&delete_hits_r);
                async move {
                    hits.fetch_add(1, Ordering::AcqRel);
                    let auth = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    seen_auth.lock().unwrap().push(auth);
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let origin = format!("http://{addr}");

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        state.devservers.set(
            "dev-post".into(),
            devserver::direct_conn(&origin, "old-tok").unwrap(),
        );
        state.devserver_feed.register_windows(
            "dev-post".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                sample_remote_record("lib-post", "w-post", chan_server::WindowKind::Workspace),
            ]))),
        );
        let remote_url: url::Url = format!("{origin}/notes?w=w-post&lib=lib-post")
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url.clone()));
        close_preflight::record_native_vocabulary(&state, None);

        // Case 1: departure timeout aborts with zero DELETE and queues an
        // error LauncherNotice.
        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_bound_for_test.lock().unwrap() =
            Some(std::time::Duration::from_millis(60));
        let timeout_outcome = request_close_window_impl(&main, &state).await.unwrap();
        assert_eq!(
            timeout_outcome,
            close_preflight::MobileLeaveOutcome::stayed("departure_timeout")
        );
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);
        {
            let notices = state.pending_notices.lock().unwrap();
            assert_eq!(notices.len(), 1);
            assert_eq!(notices[0].source_id(), "dev-post");
        }
        state.pending_notices.lock().unwrap().clear();

        // Case 2: swap conn token while departure is pending; after commit,
        // post-departure DELETE uses the current conn and emits an error
        // LauncherNotice on HTTP 500.
        *state.uncommitted_bound_for_test.lock().unwrap() = Some(std::time::Duration::from_secs(5));
        let dispatch_wait = state.pending_dispatch_notify.notified();
        let state_for_close = Arc::clone(&state);
        let main_for_close = main.clone();
        let close_task = tokio::spawn(async move {
            request_close_window_impl(&main_for_close, &state_for_close).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), dispatch_wait)
            .await
            .expect("close staged pending departure");
        state.devservers.set(
            "dev-post".into(),
            devserver::direct_conn(&origin, "fresh-tok").unwrap(),
        );
        let dispatched_home = main.url().unwrap();
        assert!(same_page(&dispatched_home, &home));
        commit_navigation(app.handle(), &state, &dispatched_home, None);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), close_task)
            .await
            .expect("close finished after commit")
            .unwrap()
            .unwrap();
        assert_eq!(outcome, close_preflight::MobileLeaveOutcome::Navigated);
        assert_eq!(delete_hits.load(Ordering::Acquire), 1);
        assert_eq!(
            seen_auth.lock().unwrap().as_slice(),
            &[Some("Bearer fresh-tok".to_string())]
        );
        {
            let notices = state.pending_notices.lock().unwrap();
            assert_eq!(notices.len(), 1);
            assert_eq!(notices[0].source_id(), "dev-post");
        }

        // Case 3: if origin ownership switches to a different devserver before
        // departure commits, zero DELETE is sent.
        state.pending_notices.lock().unwrap().clear();
        state.set_committed_url_for_test(Some(remote_url.clone()));
        close_preflight::record_native_vocabulary(&state, None);
        let dispatch_wait = state.pending_dispatch_notify.notified();
        let state_for_close = Arc::clone(&state);
        let main_for_close = main.clone();
        let close_task = tokio::spawn(async move {
            request_close_window_impl(&main_for_close, &state_for_close).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), dispatch_wait)
            .await
            .expect("second close staged pending departure");
        state.devservers.remove("dev-post");
        state.devservers.set(
            "dev-other".into(),
            devserver::direct_conn(&origin, "other-tok").unwrap(),
        );
        let dispatched_home2 = main.url().unwrap();
        assert!(same_page(&dispatched_home2, &home));
        commit_navigation(app.handle(), &state, &dispatched_home2, None);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), close_task)
            .await
            .expect("close finished after owner swap")
            .unwrap()
            .unwrap();
        assert_eq!(outcome, close_preflight::MobileLeaveOutcome::Navigated);
        assert_eq!(
            delete_hits.load(Ordering::Acquire),
            1,
            "owner change must prevent post-departure DELETE"
        );

        server.abort();
    }

    #[tokio::test]
    async fn forced_return_coalesces_echoes_rejects_stale_wid_and_skips_prompt() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let origin = "https://forced-return.example";
        let url_b: url::Url = format!("{origin}/notes?w=w-B&lib=lib-1").parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", url_b.as_str());
        state.set_committed_url_for_test(Some(url_b.clone()));
        close_preflight::close_preflight_register_impl(&state, "doc-b".into(), 1, true, None)
            .unwrap();

        // Stale Window-A echo must not kick Window B or bump navigation_epoch.
        let epoch_before = state.navigation_epoch();
        let stale = mobile_auth::mobile_back_to_computers_impl(
            app.handle(),
            &main,
            &state,
            Some("window_discarded".into()),
            Some("w-A".into()),
        )
        .await
        .unwrap();
        assert_eq!(
            stale,
            close_preflight::MobileLeaveOutcome::stayed("stale_window_echo")
        );
        assert_eq!(state.navigation_epoch(), epoch_before);
        assert_eq!(main.url().unwrap(), url_b);

        // Coalesce forced echo while an ActiveCloseWindow owns this close.
        let guard = close_preflight::ActiveCloseWindowGuard::install(
            Arc::clone(&state),
            close_preflight::ActiveCloseWindow {
                operation_id: "op-close-b".into(),
                committed_gen: state.committed_gen(),
                devserver_id: "dev-1".into(),
                window_id: Some("w-B".into()),
                dispatch_id: None,
            },
        );
        let coalesced_active = mobile_auth::mobile_back_to_computers_impl(
            app.handle(),
            &main,
            &state,
            Some("window_discarded".into()),
            Some("w-B".into()),
        )
        .await
        .unwrap();
        assert_eq!(
            coalesced_active,
            close_preflight::MobileLeaveOutcome::stayed("coalesced")
        );
        assert_eq!(state.navigation_epoch(), epoch_before);
        drop(guard);

        // Racing WS window_discarded + HTTP 410 coalesces to a single
        // navigation when the first already staged a pending launcher leave.
        state.set_defer_mock_commit_for_test(true);
        let mut preflight_rx = state.close_preflight.tap_preflight_events();
        let first = mobile_auth::mobile_back_to_computers_impl(
            app.handle(),
            &main,
            &state,
            Some("window_discarded".into()),
            Some("w-B".into()),
        )
        .await
        .unwrap();
        assert_eq!(first, close_preflight::MobileLeaveOutcome::Navigated);
        assert!(
            preflight_rx.try_recv().is_err(),
            "externally forced return must run zero interactive prompt"
        );
        let epoch_after_first = state.navigation_epoch();
        let second = mobile_auth::mobile_back_to_computers_impl(
            app.handle(),
            &main,
            &state,
            Some("window_hidden".into()),
            Some("w-B".into()),
        )
        .await
        .unwrap();
        assert_eq!(
            second,
            close_preflight::MobileLeaveOutcome::stayed("coalesced")
        );
        assert_eq!(state.navigation_epoch(), epoch_after_first);

        commit_navigation(app.handle(), &state, &home, None);
        assert_eq!(state.committed_url(), Some(home));
    }

    #[tokio::test]
    async fn provisional_failure_preserves_committed_state_android_lifecycle_and_departure_bound() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let origin = "https://provisional.example";
        let remote_a: url::Url = format!("{origin}/notes?w=w-a").parse().unwrap();
        let remote_b: url::Url = format!("{origin}/notes?w=w-b").parse().unwrap();
        let remote_b_redirected: url::Url =
            format!("{origin}/notes?w=w-b&canon=1").parse().unwrap();
        state.devservers.set(
            "dev-prov".into(),
            devserver::direct_conn(origin, "tok").unwrap(),
        );
        let main = runtime_capability::tests::window_at(&app, "main", remote_a.as_str());
        state.set_committed_url_for_test(Some(remote_a.clone()));
        state.set_committed_last_remote_origin(Some((origin.into(), "dev-prov".into())));
        wireguard::select_for_test(&state, "dev-prov", origin);
        let gen_a = state.committed_gen();
        *state.main_transport_state.lock().unwrap() = Some(state::PageTransportState {
            committed_gen: gen_a,
            navigation_epoch: state.navigation_epoch(),
            origin: origin.into(),
            target: state::PageTransportTarget::Direct {
                devserver_id: "dev-prov".into(),
            },
            proxy_generation: 1,
            ingress_instance: None,
            ready_replacement_generation: 3,
            acknowledged_generation: 0,
            latest_ready_sequence: Some((3, 99)),
            js_listener_ready: false,
            pending_ready_clear: false,
        });
        close_preflight::close_preflight_register_impl(&state, "doc-a".into(), 1, true, None)
            .unwrap();

        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        state.set_defer_mock_commit_for_test(true);

        // Part A: remote-to-Computers provisional failure keeps committed state
        // intact so Back sees remote (not launcher) and registration replays.
        let prep_home = prepared_commit_for_test(&state, "op-home", "doc-a", true);
        let dispatch_home = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            home.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                prepared_commit: Some(prep_home),
                ..Default::default()
            },
        )
        .unwrap();
        let _ = finalize_rx.recv().await.unwrap();
        assert_eq!(main_is_launcher(app.handle()), Ok(false));
        assert_eq!(state.committed_gen(), gen_a);
        assert!(state.selected_wireguard_snapshot().is_some());
        assert_eq!(
            state.last_remote_origin_snapshot(),
            Some((origin.into(), "dev-prov".into()))
        );

        assert!(fail_pending_navigation(app.handle(), &state, dispatch_home));
        let restore =
            tokio::time::timeout(std::time::Duration::from_millis(250), finalize_rx.recv())
                .await
                .expect("expected resume_and_restore finalize event before timeout")
                .expect("finalize channel closed");
        assert_eq!(
            restore.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        assert_eq!(restore.operation_id, "op-home");
        assert_eq!(main_is_launcher(app.handle()), Ok(false));
        assert_eq!(state.committed_gen(), gen_a);
        let replay =
            close_preflight::close_preflight_register_impl(&state, "doc-a".into(), 1, true, None)
                .unwrap();
        assert_eq!(replay.replacement_generation, 3);
        assert_eq!(replay.latest_ready_sequence, Some(99));

        // Part B: Android unproven onPageStarted retains recovery_op and
        // buffers boot IPC; retrying error preserves recovery_op; final error
        // restores; commit_visible records post-redirect URL without double bump.
        let prep_b = prepared_commit_for_test(&state, "op-b", "doc-a", true);
        let _dispatch_b = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            remote_b.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_last_remote_origin: Some((origin.into(), "dev-prov".into())),
                prepared_commit: Some(prep_b),
                ..Default::default()
            },
        )
        .unwrap();
        let _ = finalize_rx.recv().await.unwrap();
        on_android_page_started(app.handle(), 42, remote_b.as_str());
        assert!(state.has_pending_navigation());
        assert_eq!(
            close_preflight::record_native_vocabulary(&state, Some(1)),
            close_preflight::DocumentSupport::Registered {
                document_id: "doc-a".into(),
                protocol_version: 1,
            },
            "unproven Android boot IPC must not mutate outgoing document support"
        );
        on_android_main_frame_error(app.handle(), 42, Some(remote_b.as_str()), -6, true);
        assert!(
            state.has_pending_navigation(),
            "retrying Android error must keep pending dispatch and recovery_op"
        );
        assert!(finalize_rx.try_recv().is_err());

        on_android_main_frame_error(app.handle(), 42, Some(remote_b.as_str()), -6, false);
        assert!(!state.has_pending_navigation());
        let restore_b =
            tokio::time::timeout(std::time::Duration::from_millis(250), finalize_rx.recv())
                .await
                .expect("expected resume_and_restore finalize event before timeout")
                .expect("finalize channel closed");
        assert_eq!(
            restore_b.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        assert_eq!(restore_b.operation_id, "op-b");

        // Post-redirect URL commit + buffered boot IPC replay + symmetric guard.
        let _dispatch_redir = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            remote_b.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_last_remote_origin: Some((origin.into(), "dev-prov".into())),
                ..Default::default()
            },
        )
        .unwrap();
        on_android_page_started(app.handle(), 43, remote_b_redirected.as_str());
        close_preflight::close_preflight_register_impl(&state, "doc-b".into(), 1, true, None)
            .unwrap();
        on_android_commit_visible(app.handle(), 43, remote_b_redirected.as_str());
        let gen_b = state.committed_gen();
        assert_eq!(gen_b, gen_a + 1);
        assert_eq!(state.committed_url(), Some(remote_b_redirected.clone()));
        assert_eq!(
            state.document_support_snapshot(),
            (
                gen_b,
                close_preflight::DocumentSupport::Registered {
                    document_id: "doc-b".into(),
                    protocol_version: 1,
                }
            )
        );
        on_android_page_finished(app.handle(), 43, remote_b_redirected.as_str());
        assert_eq!(
            state.committed_gen(),
            gen_b,
            "onPageFinished with already-committed load_seq must not double-bump"
        );

        // Part C: stale dispatch_id failure never reverts overtaking dispatch N2,
        // and N2 inherits N1's recovery_op when overtaking from the same document.
        let prep_n1 = prepared_commit_for_test(&state, "op-n1", "doc-b", true);
        let n1 = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            home.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                prepared_commit: Some(prep_n1),
                ..Default::default()
            },
        )
        .unwrap();
        let _ = finalize_rx.recv().await.unwrap();
        let n2 = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            remote_a.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_last_remote_origin: Some((origin.into(), "dev-prov".into())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_ne!(n1, n2);
        assert!(
            !fail_pending_navigation(app.handle(), &state, n1),
            "stale failure for N1 must not revert newer dispatch N2"
        );
        assert!(state.has_pending_navigation());
        assert!(finalize_rx.try_recv().is_err());

        assert!(fail_pending_navigation(app.handle(), &state, n2));
        let inherited =
            tokio::time::timeout(std::time::Duration::from_millis(250), finalize_rx.recv())
                .await
                .expect("expected resume_and_restore finalize event before timeout")
                .expect("finalize channel closed");
        assert_eq!(
            inherited.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        assert_eq!(
            inherited.operation_id, "op-n1",
            "failing overtaking dispatch N2 must restore inherited recovery_op"
        );

        // Part D: Android departure bound stops WebView loading and restores.
        *state.uncommitted_check_every_for_test.lock().unwrap() = None;
        *state.uncommitted_bound_for_test.lock().unwrap() =
            Some(std::time::Duration::from_millis(50));
        let prep_bound = prepared_commit_for_test(&state, "op-bound", "doc-b", true);
        navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            home,
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                prepared_commit: Some(prep_bound),
                ..Default::default()
            },
        )
        .unwrap();
        let _ = finalize_rx.recv().await.unwrap();
        let bound_restore =
            tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
                .await
                .expect("Android departure bound restores on expiry")
                .unwrap();
        assert_eq!(
            bound_restore.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        assert_eq!(bound_restore.operation_id, "op-bound");
        assert!(fake
            .calls
            .lock()
            .unwrap()
            .contains(&"stop:main".to_string()));
        assert!(!state.has_pending_navigation());
    }

    #[tokio::test]
    async fn reload_window_runs_preflight_before_recovery_fails_closed_on_conflict_and_skips_legacy_recovery(
    ) {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let origin = "https://reload-order.example";
        let remote_url: url::Url = format!("{origin}/notes?w=w-r1").parse().unwrap();
        state.devservers.set(
            "dev-r1".into(),
            devserver::direct_conn(origin, "tok").unwrap(),
        );
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url.clone()));
        state.set_committed_last_remote_origin(Some((origin.into(), "dev-r1".into())));

        // Case 1: cancelled reload runs preflight before recovery, leaving
        // recovery_runs == 0 and last_reload unstamped.
        close_preflight::close_preflight_register_impl(&state, "doc-r1".into(), 1, true, None)
            .unwrap();
        {
            let mut preflight_rx = state.close_preflight.tap_preflight_events();
            let state_responder = Arc::clone(&state);
            let responder = tokio::spawn(async move {
                let ev = preflight_rx.recv().await.unwrap();
                assert_eq!(ev.action, close_preflight::ClosePreflightAction::Reload);
                close_preflight::close_preflight_ack_impl(
                    &state_responder,
                    &ev.request_id,
                    "doc-r1",
                )
                .unwrap();
                close_preflight::close_preflight_report_impl(
                    &state_responder,
                    clean_preflight_report(&ev.request_id, "doc-r1", "cancel", 1),
                )
                .unwrap();
            });
            let outcome = reload_window_impl(&main, &state).await.unwrap();
            responder.await.unwrap();
            assert_eq!(
                outcome,
                close_preflight::MobileLeaveOutcome::stayed("user_cancelled")
            );
            assert_eq!(state.recovery_runs.load(Ordering::Acquire), 0);
            assert!(state.last_reload.lock().unwrap().is_none());
        }

        // Case 2: ConflictUnverified fails closed into native confirmation
        // instead of bypassing silently.
        commit_navigation(app.handle(), &state, &remote_url, None);
        close_preflight::record_native_vocabulary(&state, None);
        assert_eq!(
            close_preflight::record_native_vocabulary(&state, Some(1)),
            close_preflight::DocumentSupport::ConflictUnverified
        );
        {
            let app_for_settle = app.handle().clone();
            *fake.on_show_back_confirm.lock().unwrap() = Some(Arc::new(move |req_id, _, _| {
                let app_clone = app_for_settle.clone();
                tauri::async_runtime::spawn(async move {
                    settle_back_confirm(&app_clone, req_id, false);
                });
                Ok(())
            }));
            let outcome = reload_window_impl(&main, &state).await.unwrap();
            assert_eq!(
                outcome,
                close_preflight::MobileLeaveOutcome::stayed("user_cancelled")
            );
            assert_eq!(fake.back_confirm_requests.lock().unwrap().len(), 1);
            assert_eq!(state.recovery_runs.load(Ordering::Acquire), 0);
            assert!(state.last_reload.lock().unwrap().is_none());
            *fake.on_show_back_confirm.lock().unwrap() = None;
        }

        // Case 3: LegacyBootIpc skips internal mobile_recover_connection and
        // reloads directly, stamping last_reload on dispatch Ok.
        commit_navigation(app.handle(), &state, &remote_url, None);
        assert_eq!(
            close_preflight::record_native_vocabulary(&state, None),
            close_preflight::DocumentSupport::LegacyBootIpc
        );
        let outcome = reload_window_impl(&main, &state).await.unwrap();
        assert_eq!(outcome, close_preflight::MobileLeaveOutcome::Navigated);
        assert_eq!(state.recovery_runs.load(Ordering::Acquire), 0);
        assert!(state.last_reload.lock().unwrap().is_some());
    }

    #[tokio::test]
    async fn commit_prepare_refuses_unarmed_short_lease_and_dispatches_resume_and_restore() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let remote_url: url::Url = "https://disarm.example/notes?w=1".parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url.clone()));
        close_preflight::close_preflight_register_impl(&state, "doc-disarm".into(), 1, true, None)
            .unwrap();

        for omit_field in [false, true] {
            let mut finalize_rx = state.close_preflight.tap_finalize_events();
            let approved = close_preflight::ApprovedMobilePreflight {
                committed_gen: state.committed_gen(),
                native_incarnation: state.native_incarnation(),
                document_id: "doc-disarm".into(),
                decision: close_preflight::ClosePreflightDecision::KeepOnDevice,
                report: clean_preflight_report("req-0", "doc-disarm", "keep_on_device", 1),
                action: close_preflight::ClosePreflightAction::Close,
                drain_ms: close_preflight::NORMAL_DRAIN_MS,
            };
            let state_responder = Arc::clone(&state);
            let responder = tokio::spawn(async move {
                let fin = finalize_rx.recv().await.unwrap();
                assert_eq!(fin.action, close_preflight::FinalizeAction::FreezeAndVerify);
                assert_eq!(fin.report_request_id.as_deref(), Some("req-0"));
                let payload = if omit_field {
                    serde_json::json!({
                        "operationId": fin.operation_id,
                        "requestId": fin.request_id,
                        "documentId": "doc-disarm",
                        "status": "frozen_ok",
                    })
                } else {
                    serde_json::json!({
                        "operationId": fin.operation_id,
                        "requestId": fin.request_id,
                        "documentId": "doc-disarm",
                        "status": "frozen_ok",
                        "shortLeaseDisarmed": false,
                    })
                };
                let reply: close_preflight::ClosePreflightFinalized =
                    serde_json::from_value(payload).unwrap();
                close_preflight::close_preflight_finalized_impl(&state_responder, reply).unwrap();
                finalize_rx.recv().await.unwrap()
            });
            let outcome = close_preflight::run_mobile_commit_prepare(
                &state,
                &main,
                approved,
                close_preflight::ActiveTransferKind::None,
            )
            .await;
            let restore = responder.await.unwrap();
            assert!(matches!(
                outcome,
                close_preflight::MobileCommitPrepareOutcome::Aborted { ref reason }
                    if reason == "short_lease_not_disarmed"
            ));
            assert_eq!(
                restore.action,
                close_preflight::FinalizeAction::ResumeAndRestore
            );
            assert_eq!(restore.report_request_id, None);
        }

        // Direct commit gate refuses prepared commits with short_lease_disarmed == false
        // and dispatches resume_and_restore before calling window.navigate.
        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let unready = prepared_commit_for_test(&state, "op-unready", "doc-disarm", false);
        let err = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            "https://disarm.example/notes?w=2".parse().unwrap(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                prepared_commit: Some(unready),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("short_lease_not_disarmed"), "{err}");
        assert_eq!(main.url().unwrap(), remote_url);
        let restore = finalize_rx.recv().await.unwrap();
        assert_eq!(
            restore.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        assert_eq!(restore.operation_id, "op-unready");
    }

    #[tokio::test]
    async fn not_frozen_error_duplicate_discard_and_new_operation_recovery() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let remote_url: url::Url = "https://r8.example/notes?w=1".parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url));
        close_preflight::close_preflight_register_impl(&state, "doc-r8".into(), 1, true, None)
            .unwrap();

        // Out-of-operation commit_discard returning error + not-frozen aborts
        // with "not_frozen" and dispatches resume_and_restore.
        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let target = close_preflight::VerifiedTarget {
            tab_id: "tab-id-1".into(),
            tab_lifetime_id: "tab-1".into(),
            local_edit_revision: 1,
            storage_key: Some("key-1".into()),
            copy_id: Some("copy-1".into()),
            revision: 1,
        };
        let target_for_task = target.clone();
        let approved_discard = close_preflight::ApprovedMobilePreflight {
            committed_gen: state.committed_gen(),
            native_incarnation: state.native_incarnation(),
            document_id: "doc-r8".into(),
            decision: close_preflight::ClosePreflightDecision::Discard,
            report: clean_preflight_report("req-d1", "doc-r8", "discard", 1),
            action: close_preflight::ClosePreflightAction::Close,
            drain_ms: close_preflight::NORMAL_DRAIN_MS,
        };
        let state_responder = Arc::clone(&state);
        let responder = tokio::spawn(async move {
            let freeze = finalize_rx.recv().await.unwrap();
            assert_eq!(
                freeze.action,
                close_preflight::FinalizeAction::FreezeAndVerify
            );
            close_preflight::close_preflight_finalized_impl(
                &state_responder,
                close_preflight::ClosePreflightFinalized {
                    operation_id: freeze.operation_id,
                    request_id: freeze.request_id,
                    document_id: "doc-r8".into(),
                    status: close_preflight::FinalizeStatus::FrozenOk,
                    short_lease_disarmed: false,
                    verified_targets: vec![target_for_task],
                    updated_report: None,
                    reasons: Vec::new(),
                },
            )
            .unwrap();
            let discard = finalize_rx.recv().await.unwrap();
            assert_eq!(
                discard.action,
                close_preflight::FinalizeAction::CommitDiscard
            );
            close_preflight::close_preflight_finalized_impl(
                &state_responder,
                close_preflight::ClosePreflightFinalized {
                    operation_id: discard.operation_id,
                    request_id: discard.request_id,
                    document_id: "doc-r8".into(),
                    status: close_preflight::FinalizeStatus::Error,
                    short_lease_disarmed: false,
                    verified_targets: Vec::new(),
                    updated_report: None,
                    reasons: vec!["not-frozen".into()],
                },
            )
            .unwrap();
            finalize_rx.recv().await.unwrap()
        });
        let aborted = close_preflight::run_mobile_commit_prepare(
            &state,
            &main,
            approved_discard.clone(),
            close_preflight::ActiveTransferKind::None,
        )
        .await;
        let restore = responder.await.unwrap();
        assert!(matches!(
            aborted,
            close_preflight::MobileCommitPrepareOutcome::Aborted { ref reason }
                if reason == "not_frozen"
        ));
        assert_eq!(
            restore.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );

        // Duplicate commit_discard reply returning discarded_ok + shortLeaseDisarmed
        // classifies cleanly and passes the commit gate.
        let dup_reply = close_preflight::ClosePreflightFinalized {
            operation_id: "op-dup".into(),
            request_id: "req-dup".into(),
            document_id: "doc-r8".into(),
            status: close_preflight::FinalizeStatus::DiscardedOk,
            short_lease_disarmed: true,
            verified_targets: vec![target.clone()],
            updated_report: None,
            reasons: Vec::new(),
        };
        assert_eq!(
            close_preflight::classify_discard_reply(dup_reply),
            close_preflight::PrepareStepOutcome::Discarded {
                short_lease_disarmed: true,
                verified_targets: vec![target],
            }
        );

        // A new operation's freeze_and_verify succeeds on the same committed document
        // after the prior aborted operation.
        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let state_responder = Arc::clone(&state);
        let approved_keep = close_preflight::ApprovedMobilePreflight {
            decision: close_preflight::ClosePreflightDecision::KeepOnDevice,
            ..approved_discard
        };
        let responder = tokio::spawn(async move {
            let freeze = finalize_rx.recv().await.unwrap();
            assert_eq!(
                freeze.action,
                close_preflight::FinalizeAction::FreezeAndVerify
            );
            close_preflight::close_preflight_finalized_impl(
                &state_responder,
                close_preflight::ClosePreflightFinalized {
                    operation_id: freeze.operation_id,
                    request_id: freeze.request_id,
                    document_id: "doc-r8".into(),
                    status: close_preflight::FinalizeStatus::FrozenOk,
                    short_lease_disarmed: true,
                    verified_targets: Vec::new(),
                    updated_report: None,
                    reasons: Vec::new(),
                },
            )
            .unwrap();
        });
        let ready = close_preflight::run_mobile_commit_prepare(
            &state,
            &main,
            approved_keep,
            close_preflight::ActiveTransferKind::None,
        )
        .await;
        responder.await.unwrap();
        assert!(matches!(
            ready,
            close_preflight::MobileCommitPrepareOutcome::Ready(prepared)
                if prepared.short_lease_disarmed
        ));
    }

    #[tokio::test]
    async fn request_back_to_computers_resets_prompting_to_idle_on_platform_error() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        fake.fail_back_confirm.store(true, Ordering::Release);
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let remote_url: url::Url = "https://back-err.example/notes?w=1".parse().unwrap();
        let _main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url));
        // Force ConflictUnverified so request_back_to_computers goes straight
        // to show_back_confirm without waiting out the boot-evidence timer.
        close_preflight::record_native_vocabulary(&state, None);
        close_preflight::record_native_vocabulary(&state, Some(1));

        request_back_to_computers(app.handle());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let recorded = fake.back_confirm_requests.lock().unwrap().len();
                let idle = matches!(
                    state.back_request.lock().unwrap().phase,
                    close_preflight::BackRequestPhase::Idle
                );
                if recorded >= 1 && idle {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("failed show_back_confirm must reset back_request to Idle");

        // A second Back gesture after the failure is not wedged and can
        // present a new prompt cleanly.
        fake.fail_back_confirm.store(false, Ordering::Release);
        request_back_to_computers(app.handle());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while fake.back_confirm_requests.lock().unwrap().len() < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("subsequent Back press presents prompt after prior platform error");
    }

    #[tokio::test]
    async fn android_close_window_late_outgoing_finish_and_error_aborts_delete_and_restores_page() {
        use std::sync::atomic::AtomicUsize;

        let delete_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits_r = Arc::clone(&delete_hits);
        let router = axum::Router::new().route(
            "/api/library/windows/{wid}",
            axum::routing::delete(move || {
                let hits = Arc::clone(&delete_hits_r);
                async move {
                    hits.fetch_add(1, Ordering::AcqRel);
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let origin_a = format!("http://{addr}");

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        state.devservers.set(
            "dev-a".into(),
            devserver::direct_conn(&origin_a, "tok-a").unwrap(),
        );
        state.devserver_feed.register_windows(
            "dev-a".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                sample_remote_record("lib-a", "w-a", chan_server::WindowKind::Workspace),
            ]))),
        );
        let remote_a: url::Url = format!("{origin_a}/notes?w=w-a&lib=lib-a").parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_a.as_str());
        state.set_committed_url_for_test(Some(remote_a.clone()));
        state.set_committed_last_remote_origin(Some((origin_a.clone(), "dev-a".into())));
        close_preflight::close_preflight_register_impl(&state, "doc-a".into(), 1, true, None)
            .unwrap();
        let gen_a = state.committed_gen();

        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_bound_for_test.lock().unwrap() = Some(std::time::Duration::from_secs(5));

        let mut preflight_rx = state.close_preflight.tap_preflight_events();
        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let state_responder = Arc::clone(&state);
        let responder = tokio::spawn(async move {
            let ev = preflight_rx.recv().await.unwrap();
            close_preflight::close_preflight_ack_impl(&state_responder, &ev.request_id, "doc-a")
                .unwrap();
            close_preflight::close_preflight_report_impl(
                &state_responder,
                clean_preflight_report(&ev.request_id, "doc-a", "clean", 1),
            )
            .unwrap();
            let freeze = finalize_rx.recv().await.unwrap();
            assert_eq!(
                freeze.action,
                close_preflight::FinalizeAction::FreezeAndVerify
            );
            close_preflight::close_preflight_finalized_impl(
                &state_responder,
                close_preflight::ClosePreflightFinalized {
                    operation_id: freeze.operation_id,
                    request_id: freeze.request_id,
                    document_id: "doc-a".into(),
                    status: close_preflight::FinalizeStatus::FrozenOk,
                    short_lease_disarmed: true,
                    verified_targets: Vec::new(),
                    updated_report: None,
                    reasons: Vec::new(),
                },
            )
            .unwrap();
            // Consume informational commit_point, then await resume_and_restore.
            let commit_pt = finalize_rx.recv().await.unwrap();
            assert_eq!(
                commit_pt.action,
                close_preflight::FinalizeAction::CommitPoint
            );
            finalize_rx
        });

        let dispatch_wait = state.pending_dispatch_notify.notified();
        let main_for_close = main.clone();
        let state_for_close = Arc::clone(&state);
        let close_task = tokio::spawn(async move {
            request_close_window_impl(&main_for_close, &state_for_close).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), dispatch_wait)
            .await
            .expect("close staged pending departure to Computers");

        let mut finalize_rx = responder.await.unwrap();

        // Android starts load 2 for the dispatched Computers URL (carrying its
        // unique chan_dispatch marker), then a late Finish for outgoing page A
        // arrives (even with seq 2), followed by a terminal ERROR_CONNECT on
        // Computers. The late finish must not commit or trigger DELETE A.
        let dispatched_home = main.url().unwrap();
        assert!(same_page(&dispatched_home, &home));
        assert!(
            dispatched_home
                .query_pairs()
                .any(|(k, _)| k == close_preflight::LAUNCHER_DISPATCH_PARAM),
            "launcher close departure must carry a unique dispatch marker: {dispatched_home}"
        );
        on_android_page_started(app.handle(), 2, dispatched_home.as_str());
        on_android_page_finished(app.handle(), 2, remote_a.as_str());
        assert!(
            state.has_pending_navigation(),
            "late outgoing finish must not complete pending Computers departure"
        );
        assert_eq!(state.committed_url(), Some(remote_a.clone()));
        assert_eq!(state.committed_gen(), gen_a);
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);

        on_android_main_frame_error(app.handle(), 2, Some(dispatched_home.as_str()), -6, false);

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), close_task)
            .await
            .expect("close returns StayedOnPage after terminal main-frame error")
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome,
            close_preflight::MobileLeaveOutcome::stayed("departure_failed")
        );
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);
        assert_eq!(state.committed_url(), Some(remote_a));
        assert_eq!(state.committed_gen(), gen_a);

        let restore = tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
            .await
            .expect("expected resume_and_restore after failed departure")
            .expect("finalize channel open");
        assert_eq!(
            restore.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );

        server.abort();
    }

    #[tokio::test]
    async fn superseding_allowed_url_committing_during_close_window_aborts_delete_on_android_and_ios(
    ) {
        use std::sync::atomic::AtomicUsize;

        let delete_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits_r = Arc::clone(&delete_hits);
        let router = axum::Router::new().route(
            "/api/library/windows/{wid}",
            axum::routing::delete(move || {
                let hits = Arc::clone(&delete_hits_r);
                async move {
                    hits.fetch_add(1, Ordering::AcqRel);
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let origin_a = format!("http://{addr}");
        let origin_b = "https://other-allowed.example";
        let remote_a: url::Url = format!("{origin_a}/notes?w=w-a&lib=lib-a").parse().unwrap();
        let remote_b: url::Url = format!("{origin_b}/notes?w=w-b&lib=lib-b").parse().unwrap();

        for is_android in [false, true] {
            let (_dir, state) = test_state();
            let (_library, _notify) = install_test_embedded(&state).await;
            state.listeners_proved.store(true, Ordering::Release);
            let app = runtime_capability::tests::mock_mobile_app();
            app.manage(Arc::clone(&state));
            state.devservers.set(
                "dev-a".into(),
                devserver::direct_conn(&origin_a, "tok-a").unwrap(),
            );
            state.devservers.set(
                "dev-b".into(),
                devserver::direct_conn(origin_b, "tok-b").unwrap(),
            );
            state.devserver_feed.register_windows(
                "dev-a".into(),
                Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                    sample_remote_record("lib-a", "w-a", chan_server::WindowKind::Workspace),
                ]))),
            );
            let main = runtime_capability::tests::window_at(&app, "main", remote_a.as_str());
            state.set_committed_url_for_test(Some(remote_a.clone()));
            state.set_committed_last_remote_origin(Some((origin_a.clone(), "dev-a".into())));
            close_preflight::record_native_vocabulary(&state, None);

            state.set_defer_mock_commit_for_test(true);
            *state.uncommitted_bound_for_test.lock().unwrap() =
                Some(std::time::Duration::from_secs(5));

            let dispatch_wait = state.pending_dispatch_notify.notified();
            let main_for_close = main.clone();
            let state_for_close = Arc::clone(&state);
            let close_task = tokio::spawn(async move {
                request_close_window_impl(&main_for_close, &state_for_close).await
            });
            tokio::time::timeout(std::time::Duration::from_secs(2), dispatch_wait)
                .await
                .expect("close staged pending departure to Computers");

            // While close-window is waiting for Computers to commit, an
            // unrelated allowed URL B commits instead.
            if is_android {
                on_android_page_started(app.handle(), 3, remote_b.as_str());
                on_android_commit_visible(app.handle(), 3, remote_b.as_str());
            } else {
                commit_navigation(app.handle(), &state, &remote_b, None);
            }

            let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), close_task)
                .await
                .expect("close finishes after superseding commit")
                .unwrap()
                .unwrap();
            assert_eq!(
                outcome,
                close_preflight::MobileLeaveOutcome::stayed("departure_failed"),
                "superseding allowed commit must abort close-window departure (android={is_android})"
            );
            assert_eq!(
                delete_hits.load(Ordering::Acquire),
                0,
                "superseding allowed commit must send zero DELETE A (android={is_android})"
            );
            assert_eq!(state.committed_url(), Some(remote_b.clone()));
            assert_eq!(
                state.last_remote_origin_snapshot(),
                Some((origin_b.into(), "dev-b".into()))
            );
            assert!(!state.is_computers_error_page());
        }

        server.abort();
    }

    #[tokio::test]
    async fn ios_departure_expiry_stops_webview_before_restore_notifies_and_sends_zero_delete() {
        use std::sync::atomic::AtomicUsize;

        let delete_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits_r = Arc::clone(&delete_hits);
        let router = axum::Router::new().route(
            "/api/library/windows/{wid}",
            axum::routing::delete(move || {
                let hits = Arc::clone(&delete_hits_r);
                async move {
                    hits.fetch_add(1, Ordering::AcqRel);
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let origin = format!("http://{addr}");

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        state.devservers.set(
            "dev-ios-exp".into(),
            devserver::direct_conn(&origin, "tok").unwrap(),
        );
        state.devserver_feed.register_windows(
            "dev-ios-exp".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                sample_remote_record("lib-ios", "w-ios", chan_server::WindowKind::Workspace),
            ]))),
        );
        let remote_url: url::Url = format!("{origin}/notes?w=w-ios&lib=lib-ios")
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url.clone()));
        close_preflight::close_preflight_register_impl(&state, "doc-ios".into(), 1, true, None)
            .unwrap();

        // Enable iOS uncommitted watcher with a short bound.
        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_check_every_for_test.lock().unwrap() =
            Some(std::time::Duration::from_millis(15));
        *state.uncommitted_bound_for_test.lock().unwrap() =
            Some(std::time::Duration::from_millis(60));

        let mut preflight_rx = state.close_preflight.tap_preflight_events();
        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let state_responder = Arc::clone(&state);
        let fake_responder = Arc::clone(&fake);
        let responder = tokio::spawn(async move {
            let ev = preflight_rx.recv().await.unwrap();
            close_preflight::close_preflight_ack_impl(&state_responder, &ev.request_id, "doc-ios")
                .unwrap();
            close_preflight::close_preflight_report_impl(
                &state_responder,
                clean_preflight_report(&ev.request_id, "doc-ios", "clean", 1),
            )
            .unwrap();
            let freeze = finalize_rx.recv().await.unwrap();
            assert_eq!(
                freeze.action,
                close_preflight::FinalizeAction::FreezeAndVerify
            );
            close_preflight::close_preflight_finalized_impl(
                &state_responder,
                close_preflight::ClosePreflightFinalized {
                    operation_id: freeze.operation_id.clone(),
                    request_id: freeze.request_id,
                    document_id: "doc-ios".into(),
                    status: close_preflight::FinalizeStatus::FrozenOk,
                    short_lease_disarmed: true,
                    verified_targets: Vec::new(),
                    updated_report: None,
                    reasons: Vec::new(),
                },
            )
            .unwrap();
            let cp = finalize_rx.recv().await.unwrap();
            assert_eq!(cp.action, close_preflight::FinalizeAction::CommitPoint);
            let restore =
                tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
                    .await
                    .expect("iOS expiry dispatches resume_and_restore")
                    .unwrap();
            let stopped_before_restore = fake_responder
                .calls
                .lock()
                .unwrap()
                .contains(&"stop:main".to_string());
            (restore, freeze.operation_id, stopped_before_restore)
        });

        let outcome = request_close_window_impl(&main, &state).await.unwrap();
        let (restore, expected_op, stopped_before_restore) = responder.await.unwrap();
        assert!(
            stopped_before_restore,
            "iOS expiry must invoke stop_webview_loading(\"main\") before resume_and_restore"
        );
        assert_eq!(
            restore.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        assert_eq!(restore.operation_id, expected_op);
        assert_eq!(
            outcome,
            close_preflight::MobileLeaveOutcome::stayed("departure_timeout")
        );
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);
        assert_eq!(
            fake.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.as_str() == "stop:main")
                .count(),
            1
        );
        {
            let notices = state.pending_notices.lock().unwrap();
            assert_eq!(notices.len(), 1);
            assert_eq!(notices[0].source_id(), "dev-ios-exp");
        }
        assert_eq!(state.committed_url(), Some(remote_url));

        server.abort();
    }

    #[tokio::test]
    async fn android_single_owner_expiry_stops_before_restore_and_never_stops_successor_dispatch() {
        use std::sync::atomic::AtomicUsize;

        let delete_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits_r = Arc::clone(&delete_hits);
        let router = axum::Router::new().route(
            "/api/library/windows/{wid}",
            axum::routing::delete(move || {
                let hits = Arc::clone(&delete_hits_r);
                async move {
                    hits.fetch_add(1, Ordering::AcqRel);
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let origin = format!("http://{addr}");

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        state.devservers.set(
            "dev-and-exp".into(),
            devserver::direct_conn(&origin, "tok").unwrap(),
        );
        state.devserver_feed.register_windows(
            "dev-and-exp".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                sample_remote_record("lib-and", "w-and", chan_server::WindowKind::Workspace),
            ]))),
        );
        let remote_url: url::Url = format!("{origin}/notes?w=w-and&lib=lib-and")
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url.clone()));
        close_preflight::close_preflight_register_impl(&state, "doc-and".into(), 1, true, None)
            .unwrap();

        // Part A: Android single-owner expiry invokes stop:main before restore
        // and before request_close_window_impl completes.
        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_check_every_for_test.lock().unwrap() = None;
        *state.uncommitted_bound_for_test.lock().unwrap() =
            Some(std::time::Duration::from_millis(60));

        let mut preflight_rx = state.close_preflight.tap_preflight_events();
        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let state_responder = Arc::clone(&state);
        let fake_responder = Arc::clone(&fake);
        let responder = tokio::spawn(async move {
            let ev = preflight_rx.recv().await.unwrap();
            close_preflight::close_preflight_ack_impl(&state_responder, &ev.request_id, "doc-and")
                .unwrap();
            close_preflight::close_preflight_report_impl(
                &state_responder,
                clean_preflight_report(&ev.request_id, "doc-and", "clean", 1),
            )
            .unwrap();
            let freeze = finalize_rx.recv().await.unwrap();
            close_preflight::close_preflight_finalized_impl(
                &state_responder,
                close_preflight::ClosePreflightFinalized {
                    operation_id: freeze.operation_id,
                    request_id: freeze.request_id,
                    document_id: "doc-and".into(),
                    status: close_preflight::FinalizeStatus::FrozenOk,
                    short_lease_disarmed: true,
                    verified_targets: Vec::new(),
                    updated_report: None,
                    reasons: Vec::new(),
                },
            )
            .unwrap();
            let cp = finalize_rx.recv().await.unwrap();
            assert_eq!(cp.action, close_preflight::FinalizeAction::CommitPoint);
            let restore =
                tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
                    .await
                    .expect("Android expiry dispatches resume_and_restore")
                    .unwrap();
            let stopped_before_restore = fake_responder
                .calls
                .lock()
                .unwrap()
                .contains(&"stop:main".to_string());
            (restore, stopped_before_restore)
        });

        let outcome = request_close_window_impl(&main, &state).await.unwrap();
        assert!(
            fake.calls
                .lock()
                .unwrap()
                .contains(&"stop:main".to_string()),
            "stop:main must have completed before request_close_window_impl returns"
        );
        let (restore, stopped_before_restore) = responder.await.unwrap();
        assert!(stopped_before_restore);
        assert_eq!(
            restore.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        assert_eq!(
            outcome,
            close_preflight::MobileLeaveOutcome::stayed("departure_timeout")
        );
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);
        assert_eq!(state.pending_notices.lock().unwrap().len(), 1);

        // Part B: N1's expiry timer must never call stop:main once successor N2
        // has overtaken nav.pending.
        fake.calls.lock().unwrap().clear();
        *state.uncommitted_bound_for_test.lock().unwrap() =
            Some(std::time::Duration::from_millis(45));
        let _n1 = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            home.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta::default(),
        )
        .unwrap();
        *state.uncommitted_bound_for_test.lock().unwrap() = Some(std::time::Duration::from_secs(5));
        let n2_target: url::Url = format!("{origin}/notes?w=w-and-2&lib=lib-and")
            .parse()
            .unwrap();
        let _n2 = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            n2_target.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_last_remote_origin: Some((origin.clone(), "dev-and-exp".into())),
                ..Default::default()
            },
        )
        .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        assert!(
            !fake
                .calls
                .lock()
                .unwrap()
                .contains(&"stop:main".to_string()),
            "N1 expiry must invoke zero stop:main calls once successor N2 is pending"
        );
        assert!(
            state.has_pending_navigation(),
            "successor N2 must remain pending past N1 expiry"
        );
        commit_navigation(app.handle(), &state, &n2_target, None);

        server.abort();
    }

    #[tokio::test]
    async fn back_to_computers_during_slow_fetch_aborts_focus_create_and_open_new_with_zero_remote_mutations(
    ) {
        use std::sync::atomic::AtomicUsize;

        let windows_entered = Arc::new(tokio::sync::Notify::new());
        let windows_release = Arc::new(tokio::sync::Notify::new());
        let workspaces_entered = Arc::new(tokio::sync::Notify::new());
        let workspaces_release = Arc::new(tokio::sync::Notify::new());
        let mint_hits = Arc::new(AtomicUsize::new(0));
        let visibility_hits = Arc::new(AtomicUsize::new(0));

        let w_ent = Arc::clone(&windows_entered);
        let w_rel = Arc::clone(&windows_release);
        let ws_ent = Arc::clone(&workspaces_entered);
        let ws_rel = Arc::clone(&workspaces_release);
        let m_hits = Arc::clone(&mint_hits);
        let v_hits = Arc::clone(&visibility_hits);

        let router = axum::Router::new()
            .route(
                "/api/library/windows",
                axum::routing::get(move || {
                    let entered = Arc::clone(&w_ent);
                    let release = Arc::clone(&w_rel);
                    async move {
                        let wait = release.notified();
                        tokio::pin!(wait);
                        wait.as_mut().enable();
                        entered.notify_one();
                        wait.await;
                        let mut hidden_w1 = sample_remote_record(
                            "lib-slow",
                            "w-slow-1",
                            chan_server::WindowKind::Workspace,
                        );
                        hidden_w1.hidden = true;
                        hidden_w1.workspace_path = Some("/srv/slow".into());
                        let mut hidden_w2 = sample_remote_record(
                            "lib-slow",
                            "w-slow-2",
                            chan_server::WindowKind::Workspace,
                        );
                        hidden_w2.hidden = true;
                        let mut tmux_w = sample_remote_record(
                            "lib-slow",
                            "w-tmux-slow",
                            chan_server::WindowKind::Terminal,
                        );
                        tmux_w.tmux = Some(chan_server::TmuxWindowMark {
                            connection: "c-slow".into(),
                            control: false,
                            user_label: false,
                        });
                        axum::Json(vec![hidden_w1, hidden_w2, tmux_w])
                    }
                })
                .post(move || {
                    let hits = Arc::clone(&m_hits);
                    async move {
                        hits.fetch_add(1, Ordering::AcqRel);
                        axum::Json(sample_remote_record(
                            "lib-slow",
                            "w-minted",
                            chan_server::WindowKind::Workspace,
                        ))
                    }
                }),
            )
            .route(
                "/api/library/windows/{wid}/visibility",
                axum::routing::post(move || {
                    let hits = Arc::clone(&v_hits);
                    async move {
                        hits.fetch_add(1, Ordering::AcqRel);
                        axum::http::StatusCode::NO_CONTENT
                    }
                }),
            )
            .route(
                "/api/devserver/workspaces",
                axum::routing::get(move || {
                    let entered = Arc::clone(&ws_ent);
                    let release = Arc::clone(&ws_rel);
                    async move {
                        let wait = release.notified();
                        tokio::pin!(wait);
                        wait.as_mut().enable();
                        entered.notify_one();
                        wait.await;
                        axum::Json(serde_json::json!([{
                            "prefix": "/slow-ws",
                            "path": "/srv/slow",
                            "label": "slow",
                            "on": true,
                            "status": "running",
                            "error": null,
                            "token": "tok"
                        }]))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let origin = format!("http://{addr}");

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        state.devservers.set(
            "dev-slow".into(),
            devserver::direct_conn(&origin, "tok").unwrap(),
        );
        let remote_w1: url::Url = format!("{origin}/notes?w=w-slow-1&lib=lib-slow")
            .parse()
            .unwrap();
        let remote_tmux: url::Url = format!("{origin}/term?w=w-tmux-slow&lib=lib-slow")
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_w1.as_str());

        let reset_remote = |url: &url::Url| {
            main.navigate(url.clone()).unwrap();
            commit_navigation(app.handle(), &state, url, None);
            close_preflight::record_native_vocabulary(&state, None);
        };

        // Case 1a: focus_library_window on already_open hidden window aborts
        // BEFORE set_window_visibility when Back-to-Computers wins during fetch.
        reset_remote(&remote_w1);
        let focus_task = tokio::spawn({
            let app_h = app.handle().clone();
            let state_c = Arc::clone(&state);
            let main_c = main.clone();
            async move { focus_library_window_impl(&app_h, &state_c, &main_c, "w-slow-1".into()).await }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            windows_entered.notified(),
        )
        .await
        .expect("focus entered slow fetch");
        mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
        windows_release.notify_one();
        let outcome = focus_task.await.unwrap().unwrap();
        assert_eq!(
            outcome,
            close_preflight::MobileLeaveOutcome::stayed("navigation_changed")
        );
        assert_eq!(visibility_hits.load(Ordering::Acquire), 0);
        assert!(same_page(&main.url().unwrap(), &home));

        // Case 1b: focus_library_window switching to hidden w-slow-2 aborts
        // BEFORE preflight and prepare_open_existing_window.
        reset_remote(&remote_w1);
        let focus_task2 = tokio::spawn({
            let app_h = app.handle().clone();
            let state_c = Arc::clone(&state);
            let main_c = main.clone();
            async move { focus_library_window_impl(&app_h, &state_c, &main_c, "w-slow-2".into()).await }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            windows_entered.notified(),
        )
        .await
        .expect("focus w-slow-2 entered slow fetch");
        mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
        windows_release.notify_one();
        assert_eq!(
            focus_task2.await.unwrap().unwrap(),
            close_preflight::MobileLeaveOutcome::stayed("navigation_changed")
        );
        assert_eq!(visibility_hits.load(Ordering::Acquire), 0);
        assert!(same_page(&main.url().unwrap(), &home));

        // Case 2: create_library_window aborts BEFORE preflight and minting
        // when Back-to-Computers wins during workspace fetch.
        reset_remote(&remote_w1);
        let create_task = tokio::spawn({
            let app_h = app.handle().clone();
            let state_c = Arc::clone(&state);
            let main_c = main.clone();
            async move {
                create_library_window_impl(
                    &app_h,
                    &state_c,
                    &main_c,
                    chan_server::WindowKind::Workspace,
                    Some("slow-ws".into()),
                )
                .await
            }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            workspaces_entered.notified(),
        )
        .await
        .expect("create entered slow workspace fetch");
        mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
        workspaces_release.notify_one();
        assert_eq!(
            create_task.await.unwrap().unwrap(),
            close_preflight::MobileLeaveOutcome::stayed("navigation_changed")
        );
        assert_eq!(mint_hits.load(Ordering::Acquire), 0);
        assert!(same_page(&main.url().unwrap(), &home));

        // Case 3a: open_new_window on a workspace window aborts BEFORE minting
        // when Back-to-Computers wins during window fetch.
        reset_remote(&remote_w1);
        let open_ws_task = tokio::spawn({
            let app_h = app.handle().clone();
            let state_c = Arc::clone(&state);
            let main_c = main.clone();
            async move { open_new_window_impl(&app_h, &state_c, &main_c).await }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            windows_entered.notified(),
        )
        .await
        .expect("open_new_window entered slow fetch");
        mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
        windows_release.notify_one();
        assert_eq!(
            open_ws_task.await.unwrap().unwrap(),
            close_preflight::MobileLeaveOutcome::stayed("navigation_changed")
        );
        assert_eq!(mint_hits.load(Ordering::Acquire), 0);
        assert!(same_page(&main.url().unwrap(), &home));

        // Case 3b: open_new_window on a tmux window aborts BEFORE dispatching
        // TMUX_NEW_WINDOW_DISPATCH_JS when Back-to-Computers wins during fetch
        // AND also when Back-to-Computers wins before the UI-thread eval turn.
        reset_remote(&remote_tmux);
        let ui_hook_hits = Arc::new(AtomicUsize::new(0));
        {
            let hits = Arc::clone(&ui_hook_hits);
            *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
                hits.fetch_add(1, Ordering::AcqRel);
                job();
                Ok(())
            }));
        }
        let open_tmux_task = tokio::spawn({
            let app_h = app.handle().clone();
            let state_c = Arc::clone(&state);
            let main_c = main.clone();
            async move { open_new_window_impl(&app_h, &state_c, &main_c).await }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            windows_entered.notified(),
        )
        .await
        .expect("open_new_window tmux entered slow fetch");
        mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
        windows_release.notify_one();
        assert_eq!(
            open_tmux_task.await.unwrap().unwrap(),
            close_preflight::MobileLeaveOutcome::stayed("navigation_changed")
        );
        assert_eq!(
            ui_hook_hits.load(Ordering::Acquire),
            0,
            "superseded tmux open_new_window must not even schedule TMUX eval"
        );
        *state.main_thread_dispatch_hook.lock().unwrap() = None;
        assert_eq!(mint_hits.load(Ordering::Acquire), 0);
        assert!(same_page(&main.url().unwrap(), &home));

        server.abort();
    }

    #[tokio::test]
    async fn navigate_guarded_timeout_cancels_pending_once_and_awaits_running_without_spurious_restore(
    ) {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let origin = "https://guarded-race.example";
        let start_url: url::Url = format!("{origin}/notes?w=w1").parse().unwrap();
        let target_url: url::Url = format!("{origin}/notes?w=w2").parse().unwrap();
        let conn = devserver::direct_conn(origin, "tok").unwrap();
        state.devservers.set("dev-guard".into(), conn.clone());
        let main = runtime_capability::tests::window_at(&app, "main", start_url.as_str());
        state.set_committed_url_for_test(Some(start_url.clone()));
        close_preflight::close_preflight_register_impl(&state, "doc-guard".into(), 1, true, None)
            .unwrap();
        let mut finalize_rx = state.close_preflight.tap_finalize_events();

        // Case A: timeout while UI closure is still PENDING atomically cancels
        // it and dispatches resume_and_restore exactly once.
        *state.navigate_guarded_timeout_for_test.lock().unwrap() =
            Some(std::time::Duration::from_millis(40));
        type QueuedJob = Box<dyn FnOnce() + Send + 'static>;
        let queued_job: Arc<Mutex<Option<QueuedJob>>> = Arc::new(Mutex::new(None));
        {
            let slot = Arc::clone(&queued_job);
            *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
                *slot.lock().unwrap() = Some(job);
                Ok(())
            }));
        }
        let gen_before = state.committed_gen();
        let prep_pending =
            prepared_commit_for_test(&state, "op-pending-timeout", "doc-guard", true);
        let err = wireguard::navigate_guarded(
            app.handle(),
            &state,
            "dev-guard",
            &conn,
            main.clone(),
            target_url.clone(),
            wireguard::NavigationFence {
                operation_epoch: None,
                reconnect: None,
                opened: None,
                claim: state::NavigationClaim::Force,
                prepared_commit: Some(prep_pending),
                departure_tx: None,
            },
        )
        .await
        .expect_err("PENDING timeout must return Err");
        assert!(err.contains("timed out"), "{err}");

        let restore = finalize_rx
            .try_recv()
            .expect("PENDING timeout dispatches resume_and_restore once");
        assert_eq!(
            restore.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        assert_eq!(restore.operation_id, "op-pending-timeout");

        // Running the delayed UI closure after PENDING -> CANCELLED must be a
        // complete no-op: no navigation and no second restore.
        let delayed = queued_job
            .lock()
            .unwrap()
            .take()
            .expect("hook captured queued UI closure");
        delayed();
        assert!(
            finalize_rx.try_recv().is_err(),
            "cancelled UI closure must not send a second finalize event"
        );
        assert_eq!(main.url().unwrap(), start_url);
        assert_eq!(state.committed_gen(), gen_before);
        assert!(!state.has_pending_navigation());

        // Case B: timeout arriving AFTER PENDING -> RUNNING awaits the real
        // Ok(()) outcome with zero spurious resume_and_restore.
        let entered = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        {
            let entered_hook = Arc::clone(&entered);
            let release_hook = Arc::clone(&release);
            *state.after_ui_running_hook.lock().unwrap() = Some(Arc::new(move || {
                {
                    let mut flag = entered_hook.0.lock().unwrap();
                    *flag = true;
                    entered_hook.1.notify_all();
                }
                let mut rel = release_hook.0.lock().unwrap();
                while !*rel {
                    rel = release_hook.1.wait(rel).unwrap();
                }
            }));
            *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(|job| {
                std::thread::spawn(job);
                Ok(())
            }));
        }

        let prep_running =
            prepared_commit_for_test(&state, "op-running-timeout", "doc-guard", true);
        let nav_task = tokio::spawn({
            let app_h = app.handle().clone();
            let state_c = Arc::clone(&state);
            let conn_c = conn.clone();
            let main_c = main.clone();
            let target_c = target_url.clone();
            async move {
                wireguard::navigate_guarded(
                    &app_h,
                    &state_c,
                    "dev-guard",
                    &conn_c,
                    main_c,
                    target_c,
                    wireguard::NavigationFence {
                        operation_epoch: None,
                        reconnect: None,
                        opened: None,
                        claim: state::NavigationClaim::Force,
                        prepared_commit: Some(prep_running),
                        departure_tx: None,
                    },
                )
                .await
            }
        });

        // Wait until UI thread has transitioned PENDING -> RUNNING, sleep well
        // past the 40 ms timeout, then release the UI thread.
        tokio::task::spawn_blocking({
            let entered_wait = Arc::clone(&entered);
            move || {
                let mut flag = entered_wait.0.lock().unwrap();
                while !*flag {
                    flag = entered_wait.1.wait(flag).unwrap();
                }
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(90)).await;
        {
            let mut rel = release.0.lock().unwrap();
            *rel = true;
            release.1.notify_all();
        }

        nav_task
            .await
            .unwrap()
            .expect("RUNNING UI turn must return its real Ok(()) outcome");
        *state.main_thread_dispatch_hook.lock().unwrap() = None;
        *state.after_ui_running_hook.lock().unwrap() = None;
        *state.navigate_guarded_timeout_for_test.lock().unwrap() = None;

        assert_eq!(main.url().unwrap(), target_url);
        let cp = finalize_rx.try_recv().expect("commit_point sent");
        assert_eq!(cp.action, close_preflight::FinalizeAction::CommitPoint);
        assert!(
            finalize_rx.try_recv().is_err(),
            "RUNNING timeout must dispatch zero spurious resume_and_restore events"
        );
    }

    #[tokio::test]
    async fn default_mobile_platform_show_back_confirm_returns_err_and_resets_back_request_to_idle()
    {
        struct DefaultBackConfirmPlatform;
        impl MobilePlatform for DefaultBackConfirmPlatform {
            fn client_label_prefix(&self) -> &'static str {
                "default"
            }
            fn build_id(&self) -> &'static str {
                "default-build"
            }
            fn install_webview_proxy(&self, _: &crate::ProxyClient) -> Result<(), String> {
                Ok(())
            }
            fn install_cookies(
                &self,
                _origin: &str,
                _gate: &str,
                _csrf: &str,
                _access: Option<AccessGuard>,
            ) -> Result<(), String> {
                Ok(())
            }
            fn stop_webview_loading(&self, _window_label: &str) -> Result<(), String> {
                Ok(())
            }
            fn start_signin(
                &self,
                _authorize_url: &str,
                _gateway_id: &str,
                _attempt: Arc<GatewayAttempt>,
                _shutdown: tokio::sync::watch::Receiver<bool>,
            ) -> Result<(), String> {
                Ok(())
            }
            fn load_pat(&self, _account: &str) -> Result<Option<StoredPat>, String> {
                Ok(None)
            }
            fn store_pat(&self, _account: &str, _pat: &StoredPat) -> Result<(), String> {
                Ok(())
            }
            fn clear_pat(&self, _account: &str) -> Result<(), String> {
                Ok(())
            }
        }

        let err = DefaultBackConfirmPlatform
            .show_back_confirm(1, "Title", "Message")
            .expect_err("default show_back_confirm must fail closed instead of no-op Ok(())");
        assert!(err.contains("unavailable"), "{err}");

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let _ = state.platform.set(Arc::new(DefaultBackConfirmPlatform));
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let remote_url: url::Url = "https://default-plat.example/notes?w=1".parse().unwrap();
        let _main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url));
        close_preflight::record_native_vocabulary(&state, None);
        close_preflight::record_native_vocabulary(&state, Some(1));

        request_back_to_computers(app.handle());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if matches!(
                    state.back_request.lock().unwrap().phase,
                    close_preflight::BackRequestPhase::Idle
                ) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("default show_back_confirm Err must reset BackRequestState to Idle");
    }

    #[tokio::test]
    async fn forced_window_hidden_preserves_finalize_on_launcher_failure_and_adopts_on_provisional_failure(
    ) {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let origin = "https://adopt-finalize.example";
        let remote_url: url::Url = format!("{origin}/notes?w=w-adopt&lib=lib-adopt")
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url));
        close_preflight::close_preflight_register_impl(&state, "doc-adopt".into(), 1, true, None)
            .unwrap();

        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let approved_discard = close_preflight::ApprovedMobilePreflight {
            committed_gen: state.committed_gen(),
            native_incarnation: state.native_incarnation(),
            document_id: "doc-adopt".into(),
            decision: close_preflight::ClosePreflightDecision::Discard,
            report: clean_preflight_report("req-adopt", "doc-adopt", "discard", 1),
            action: close_preflight::ClosePreflightAction::Close,
            drain_ms: close_preflight::NORMAL_DRAIN_MS,
        };
        let prepare_task = tokio::spawn({
            let state_c = Arc::clone(&state);
            let main_c = main.clone();
            async move {
                close_preflight::run_mobile_commit_prepare(
                    &state_c,
                    &main_c,
                    approved_discard,
                    close_preflight::ActiveTransferKind::None,
                )
                .await
            }
        });

        let freeze = tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
            .await
            .expect("freeze_and_verify dispatched")
            .unwrap();
        assert_eq!(
            freeze.action,
            close_preflight::FinalizeAction::FreezeAndVerify
        );
        close_preflight::close_preflight_finalized_impl(
            &state,
            close_preflight::ClosePreflightFinalized {
                operation_id: freeze.operation_id.clone(),
                request_id: freeze.request_id,
                document_id: "doc-adopt".into(),
                status: close_preflight::FinalizeStatus::FrozenOk,
                short_lease_disarmed: false,
                verified_targets: vec![close_preflight::VerifiedTarget {
                    tab_id: "t1".into(),
                    tab_lifetime_id: "lt1".into(),
                    local_edit_revision: 1,
                    copy_id: Some("c1".into()),
                    storage_key: Some("k1".into()),
                    revision: 1,
                }],
                updated_report: None,
                reasons: Vec::new(),
            },
        )
        .unwrap();

        let discard = tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
            .await
            .expect("commit_discard dispatched")
            .unwrap();
        assert_eq!(
            discard.action,
            close_preflight::FinalizeAction::CommitDiscard
        );
        let op_discard = discard.operation_id.clone();

        // Part 1: forced window_hidden with failing launcher proof returns
        // launcher_unavailable WITHOUT retiring the in-flight commit_discard
        // finalize waiter.
        state.mobile_suspended.store(true, Ordering::Release);
        state.listeners_proved.store(false, Ordering::Release);
        let unavail = mobile_auth::mobile_back_to_computers_impl(
            app.handle(),
            &main,
            &state,
            Some("window_hidden".into()),
            Some("w-adopt".into()),
        )
        .await
        .unwrap();
        assert_eq!(
            unavail,
            close_preflight::MobileLeaveOutcome::stayed("launcher_unavailable")
        );
        tokio::task::yield_now().await;
        assert!(
            !prepare_task.is_finished(),
            "failed launcher proof must not retire the active commit_discard finalize waiter"
        );
        assert!(finalize_rx.try_recv().is_err());

        // Part 2: forced window_hidden with proved launcher adopts op_discard
        // into nav.pending.recovery_ops; provisional failure restores op_discard.
        state.mobile_suspended.store(false, Ordering::Release);
        state.listeners_proved.store(true, Ordering::Release);
        state.cancel_listener_recovery();
        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_bound_for_test.lock().unwrap() = Some(std::time::Duration::from_secs(5));

        let forced_nav = mobile_auth::mobile_back_to_computers_impl(
            app.handle(),
            &main,
            &state,
            Some("window_hidden".into()),
            Some("w-adopt".into()),
        )
        .await
        .unwrap();
        assert_eq!(forced_nav, close_preflight::MobileLeaveOutcome::Navigated);

        let prep_outcome = tokio::time::timeout(std::time::Duration::from_secs(2), prepare_task)
            .await
            .expect("prepare task woke when forced nav adopted finalize")
            .unwrap();
        assert!(matches!(
            prep_outcome,
            close_preflight::MobileCommitPrepareOutcome::Aborted { ref reason }
                if reason == "navigation_changed"
        ));
        assert!(
            finalize_rx.try_recv().is_err(),
            "adopted operation must not be restored prematurely while forced navigation is pending"
        );

        let pending_dispatch_id = state
            .navigation_lock
            .lock()
            .unwrap()
            .pending
            .as_ref()
            .expect("forced nav is pending")
            .dispatch_id;
        assert!(fail_pending_navigation(
            app.handle(),
            &state,
            pending_dispatch_id
        ));

        let restore = tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
            .await
            .expect(
                "provisional failure of forced nav dispatches resume_and_restore for adopted op",
            )
            .unwrap();
        assert_eq!(
            restore.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        assert_eq!(restore.operation_id, op_discard);
    }

    #[tokio::test]
    async fn commit_prepare_dispatches_resume_and_restore_on_freeze_vetoes_and_same_doc_discard_nav_change(
    ) {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let remote_url: url::Url = "https://rollback-arms.example/notes?w=1".parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url));
        close_preflight::close_preflight_register_impl(&state, "doc-rb".into(), 1, true, None)
            .unwrap();

        let base_approved = close_preflight::ApprovedMobilePreflight {
            committed_gen: state.committed_gen(),
            native_incarnation: state.native_incarnation(),
            document_id: "doc-rb".into(),
            decision: close_preflight::ClosePreflightDecision::KeepOnDevice,
            report: clean_preflight_report("req-rb", "doc-rb", "keep_on_device", 1),
            action: close_preflight::ClosePreflightAction::Close,
            drain_ms: close_preflight::NORMAL_DRAIN_MS,
        };

        // Freeze abort arms that must dispatch resume_and_restore on the same document.
        for (status, reasons, expected_reason) in [
            (
                close_preflight::FinalizeStatus::Error,
                vec!["boom".to_string()],
                "finalize_error",
            ),
            (close_preflight::FinalizeStatus::Stale, Vec::new(), "stale"),
            (
                close_preflight::FinalizeStatus::CopyUnavailable,
                Vec::new(),
                "copy_unavailable",
            ),
            (
                close_preflight::FinalizeStatus::RemoveFailed,
                Vec::new(),
                "remove_failed",
            ),
        ] {
            let mut finalize_rx = state.close_preflight.tap_finalize_events();
            let state_r = Arc::clone(&state);
            let responder = tokio::spawn(async move {
                let freeze = finalize_rx.recv().await.unwrap();
                assert_eq!(
                    freeze.action,
                    close_preflight::FinalizeAction::FreezeAndVerify
                );
                close_preflight::close_preflight_finalized_impl(
                    &state_r,
                    close_preflight::ClosePreflightFinalized {
                        operation_id: freeze.operation_id.clone(),
                        request_id: freeze.request_id,
                        document_id: "doc-rb".into(),
                        status,
                        short_lease_disarmed: false,
                        verified_targets: Vec::new(),
                        updated_report: None,
                        reasons,
                    },
                )
                .unwrap();
                let restore =
                    tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
                        .await
                        .expect("expected resume_and_restore")
                        .unwrap();
                (restore, freeze.operation_id)
            });
            let outcome = close_preflight::run_mobile_commit_prepare(
                &state,
                &main,
                base_approved.clone(),
                close_preflight::ActiveTransferKind::None,
            )
            .await;
            let (restore, expected_op) = responder.await.unwrap();
            assert!(
                matches!(
                    outcome,
                    close_preflight::MobileCommitPrepareOutcome::Aborted { ref reason }
                        if reason == expected_reason
                ),
                "unexpected outcome {outcome:?} for {expected_reason}"
            );
            assert_eq!(
                restore.action,
                close_preflight::FinalizeAction::ResumeAndRestore
            );
            assert_eq!(restore.operation_id, expected_op);
        }

        // Freeze Error { not_frozen: true } skips resume_and_restore.
        {
            let mut finalize_rx = state.close_preflight.tap_finalize_events();
            let state_r = Arc::clone(&state);
            let responder = tokio::spawn(async move {
                let freeze = finalize_rx.recv().await.unwrap();
                close_preflight::close_preflight_finalized_impl(
                    &state_r,
                    close_preflight::ClosePreflightFinalized {
                        operation_id: freeze.operation_id,
                        request_id: freeze.request_id,
                        document_id: "doc-rb".into(),
                        status: close_preflight::FinalizeStatus::Error,
                        short_lease_disarmed: false,
                        verified_targets: Vec::new(),
                        updated_report: None,
                        reasons: vec!["not-frozen".into()],
                    },
                )
                .unwrap();
                finalize_rx
            });
            let outcome = close_preflight::run_mobile_commit_prepare(
                &state,
                &main,
                base_approved.clone(),
                close_preflight::ActiveTransferKind::None,
            )
            .await;
            let mut finalize_rx = responder.await.unwrap();
            assert!(matches!(
                outcome,
                close_preflight::MobileCommitPrepareOutcome::Aborted { ref reason }
                    if reason == "not_frozen"
            ));
            assert!(finalize_rx.try_recv().is_err());
        }

        // Same-document NavigationChanged during commit_discard (with no pending
        // nav owning the op) must dispatch resume_and_restore.
        {
            let mut finalize_rx = state.close_preflight.tap_finalize_events();
            let state_r = Arc::clone(&state);
            let approved_discard = close_preflight::ApprovedMobilePreflight {
                decision: close_preflight::ClosePreflightDecision::Discard,
                report: clean_preflight_report("req-rb-d", "doc-rb", "discard", 2),
                ..base_approved
            };
            let responder = tokio::spawn(async move {
                let freeze = finalize_rx.recv().await.unwrap();
                close_preflight::close_preflight_finalized_impl(
                    &state_r,
                    close_preflight::ClosePreflightFinalized {
                        operation_id: freeze.operation_id.clone(),
                        request_id: freeze.request_id,
                        document_id: "doc-rb".into(),
                        status: close_preflight::FinalizeStatus::FrozenOk,
                        short_lease_disarmed: false,
                        verified_targets: vec![close_preflight::VerifiedTarget {
                            tab_id: "t1".into(),
                            tab_lifetime_id: "lt1".into(),
                            local_edit_revision: 1,
                            copy_id: Some("c1".into()),
                            storage_key: Some("k1".into()),
                            revision: 1,
                        }],
                        updated_report: None,
                        reasons: Vec::new(),
                    },
                )
                .unwrap();
                let discard = finalize_rx.recv().await.unwrap();
                assert_eq!(
                    discard.action,
                    close_preflight::FinalizeAction::CommitDiscard
                );
                state_r.close_preflight.retire_active();
                let restore =
                    tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
                        .await
                        .expect("same-document discard NavigationChanged dispatches restore")
                        .unwrap();
                (restore, discard.operation_id)
            });
            let outcome = close_preflight::run_mobile_commit_prepare(
                &state,
                &main,
                approved_discard,
                close_preflight::ActiveTransferKind::None,
            )
            .await;
            let (restore, expected_op) = responder.await.unwrap();
            assert!(matches!(
                outcome,
                close_preflight::MobileCommitPrepareOutcome::Aborted { ref reason }
                    if reason == "navigation_changed"
            ));
            assert_eq!(
                restore.action,
                close_preflight::FinalizeAction::ResumeAndRestore
            );
            assert_eq!(restore.operation_id, expected_op);
        }
    }

    #[tokio::test]
    async fn remote_reload_with_broken_proxy_probe_returns_err_keeps_editor_mounted_and_schedules_retry(
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let (dir, state) = test_state();
        let embedded = embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let fabric = wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        state.listeners_proved.store(true, Ordering::Release);
        fabric.set_proxy_loopback_allowed(true);

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let origin = "https://reload-broken-proxy.example";
        let remote_url: url::Url = format!("{origin}/notes?w=w-rel").parse().unwrap();
        state.devservers.set(
            "dev-rel".into(),
            devserver::direct_conn(origin, "tok").unwrap(),
        );
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url.clone()));
        state.set_committed_last_remote_origin(Some((origin.into(), "dev-rel".into())));
        close_preflight::close_preflight_register_impl(&state, "doc-rel".into(), 1, true, None)
            .unwrap();

        let old_bearer = state.embedded().unwrap().launcher_token();
        fabric.queue_proxy_probe_for_test(Err(std::io::ErrorKind::WouldBlock));

        let mut preflight_rx = state.close_preflight.tap_preflight_events();
        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let state_responder = Arc::clone(&state);
        let responder = tokio::spawn(async move {
            let ev = preflight_rx.recv().await.unwrap();
            assert_eq!(ev.action, close_preflight::ClosePreflightAction::Reload);
            close_preflight::close_preflight_ack_impl(&state_responder, &ev.request_id, "doc-rel")
                .unwrap();
            close_preflight::close_preflight_report_impl(
                &state_responder,
                clean_preflight_report(&ev.request_id, "doc-rel", "clean", 1),
            )
            .unwrap();
        });

        let err = reload_window_impl(&main, &state)
            .await
            .expect_err("broken proxy probe during remote reload must return Err");
        responder.await.unwrap();
        assert!(err.contains("proxy listener identity is unknown"), "{err}");

        // Editor stays mounted and unfrozen (never parked on computers_unavailable_url).
        assert_eq!(main.url().unwrap(), remote_url);
        assert_ne!(main.url().unwrap(), computers_unavailable_url());
        assert_eq!(state.committed_url(), Some(remote_url));
        assert!(
            finalize_rx.try_recv().is_err(),
            "failed remote reload recovery must leave editor unfrozen"
        );
        assert!(
            !state.listeners_proved.load(Ordering::Acquire),
            "listeners_proved must be revoked on proxy probe failure"
        );
        assert_ne!(
            state.embedded().unwrap().launcher_token(),
            old_bearer,
            "launcher bearer must still rotate on failure"
        );
        assert!(
            state.listener_recovery.lock().unwrap().is_some(),
            "listener recovery retry must be scheduled"
        );

        // Verify proxy loopback was revoked (HTTP 403 on loopback target).
        let embedded_addr = state.embedded().unwrap().addr();
        let mut client = tokio::net::TcpStream::connect(fabric.address())
            .await
            .unwrap();
        client
            .write_all(
                format!(
                    "GET http://{embedded_addr}/ HTTP/1.1\r\nHost: {embedded_addr}\r\nProxy-Authorization: {}\r\nConnection: close\r\n\r\n", fabric.proxy_client().authorization()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut status_line = String::new();
        tokio::io::BufReader::new(client)
            .read_line(&mut status_line)
            .await
            .unwrap();
        assert!(
            status_line.starts_with("HTTP/1.1 403"),
            "proxy loopback must be revoked after broken probe: {status_line:?}"
        );

        state.cancel_listener_recovery();
    }

    #[tokio::test]
    async fn remote_reload_non_parking_holds_through_retry_backoff_and_clears_when_superseded() {
        let (dir, state) = test_state();
        let embedded = embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let fabric = wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        state.listeners_proved.store(true, Ordering::Release);
        fabric.set_proxy_loopback_allowed(true);

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let origin = "https://reload-retry-nonpark.example";
        let remote_url: url::Url = format!("{origin}/notes?w=w-retry").parse().unwrap();
        state.devservers.set(
            "dev-retry".into(),
            devserver::direct_conn(origin, "tok").unwrap(),
        );
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url.clone()));
        state.set_committed_last_remote_origin(Some((origin.into(), "dev-retry".into())));
        close_preflight::close_preflight_register_impl(&state, "doc-retry".into(), 1, true, None)
            .unwrap();

        // Queue two consecutive WouldBlock probe failures: the first fails the
        // initial reload attempt, and the second fails inside the scheduled
        // retry_listeners loop after RECOVERY_INITIAL_BACKOFF.
        fabric.queue_proxy_probe_for_test(Err(std::io::ErrorKind::WouldBlock));
        fabric.queue_proxy_probe_for_test(Err(std::io::ErrorKind::WouldBlock));

        let park_dispatches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let count = Arc::clone(&park_dispatches);
            *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
                count.fetch_add(1, Ordering::AcqRel);
                job();
                Ok(())
            }));
        }

        let mut preflight_rx = state.close_preflight.tap_preflight_events();
        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let (tap_tx, mut tap_rx) = tokio::sync::mpsc::unbounded_channel();
        *state.recovery_event_tap.lock().unwrap() = Some(tap_tx);
        let state_responder = Arc::clone(&state);
        let responder = tokio::spawn(async move {
            let ev = preflight_rx.recv().await.unwrap();
            assert_eq!(ev.action, close_preflight::ClosePreflightAction::Reload);
            close_preflight::close_preflight_ack_impl(
                &state_responder,
                &ev.request_id,
                "doc-retry",
            )
            .unwrap();
            close_preflight::close_preflight_report_impl(
                &state_responder,
                clean_preflight_report(&ev.request_id, "doc-retry", "clean", 1),
            )
            .unwrap();
        });

        let err = reload_window_impl(&main, &state)
            .await
            .expect_err("initial broken proxy probe must return Err");
        responder.await.unwrap();
        assert!(err.contains("proxy listener identity is unknown"), "{err}");
        assert!(state.is_non_parking_reload_active());

        // Drain initial Retrying event, then wait past the first retry backoff
        // for the retry task's own probe failure and Retrying publication.
        let first_retry = tokio::time::timeout(std::time::Duration::from_secs(2), tap_rx.recv())
            .await
            .expect("initial Retrying event emitted")
            .unwrap();
        assert_eq!(first_retry["phase"], "retrying");

        let second_retry = tokio::time::timeout(std::time::Duration::from_secs(3), tap_rx.recv())
            .await
            .expect("retry_listeners second failure must emit Retrying")
            .unwrap();
        assert_eq!(second_retry["phase"], "retrying");

        // After the retry failed, the mounted editor URL and committed state
        // must remain unchanged and unfrozen (never parked on computers_unavailable_url).
        assert_eq!(main.url().unwrap(), remote_url);
        assert_ne!(main.url().unwrap(), computers_unavailable_url());
        assert_eq!(state.committed_url(), Some(remote_url.clone()));
        assert!(!state.is_computers_error_page());
        assert!(finalize_rx.try_recv().is_err());
        assert!(state.is_non_parking_reload_active());
        assert_eq!(
            park_dispatches.load(Ordering::Acquire),
            0,
            "non-parking reload retry failure must not schedule listener-failure parking"
        );
        *state.main_thread_dispatch_hook.lock().unwrap() = None;

        // A superseding user navigation clears non-parking reload mode cleanly.
        let _claim = state.claim_async_leave_ticket();
        assert!(!state.is_non_parking_reload_active());

        state.cancel_listener_recovery();
    }

    #[tokio::test]
    async fn remote_reload_joining_inflight_recovery_keeps_editor_unparked_on_failure() {
        let (dir, state) = test_state();
        let embedded = embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let fabric = wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        state.listeners_proved.store(true, Ordering::Release);
        fabric.set_proxy_loopback_allowed(true);

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let origin = "https://reload-join-inflight.example";
        let remote_url: url::Url = format!("{origin}/notes?w=w-join").parse().unwrap();
        state.devservers.set(
            "dev-join".into(),
            devserver::direct_conn(origin, "tok").unwrap(),
        );
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url.clone()));
        state.set_committed_last_remote_origin(Some((origin.into(), "dev-join".into())));
        close_preflight::close_preflight_register_impl(&state, "doc-join".into(), 1, true, None)
            .unwrap();

        // Pause an already-in-flight parking mobile_recover_connection behind
        // recovery_gate so reload joins it before the failing probe runs.
        let gate = Arc::new(tokio::sync::Notify::new());
        *state.recovery_gate.lock().unwrap() = Some(Arc::clone(&gate));
        fabric.queue_proxy_probe_for_test(Err(std::io::ErrorKind::WouldBlock));

        let park_dispatches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let count = Arc::clone(&park_dispatches);
            *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
                count.fetch_add(1, Ordering::AcqRel);
                job();
                Ok(())
            }));
        }

        let inflight_task = tokio::spawn({
            let app_h = app.handle().clone();
            let main_c = main.clone();
            let state_c = Arc::clone(&state);
            async move {
                mobile_auth::mobile_recover_connection_internal(&app_h, &main_c, &state_c, true)
                    .await
            }
        });

        // Wait until the parking recovery task is registered and blocked at the gate.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while state.recovery_runs.load(Ordering::Acquire) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("in-flight recovery entered gate");

        let mut preflight_rx = state.close_preflight.tap_preflight_events();
        let state_responder = Arc::clone(&state);
        let responder = tokio::spawn(async move {
            let ev = preflight_rx.recv().await.unwrap();
            assert_eq!(ev.action, close_preflight::ClosePreflightAction::Reload);
            close_preflight::close_preflight_ack_impl(&state_responder, &ev.request_id, "doc-join")
                .unwrap();
            close_preflight::close_preflight_report_impl(
                &state_responder,
                clean_preflight_report(&ev.request_id, "doc-join", "clean", 1),
            )
            .unwrap();
        });

        let reload_task = tokio::spawn({
            let main_c = main.clone();
            let state_c = Arc::clone(&state);
            async move { reload_window_impl(&main_c, &state_c).await }
        });

        // Wait until reload completes preflight and arms non-parking mode before
        // joining the in-flight recovery slot, then release the gate.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !state.is_non_parking_reload_active() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("reload armed non-parking mode before joining in-flight recovery");
        responder.await.unwrap();
        gate.notify_waiters();

        let reload_err = reload_task
            .await
            .unwrap()
            .expect_err("joined reload failure must return Err");
        let inflight_err = inflight_task
            .await
            .unwrap()
            .expect_err("in-flight recovery failure must return Err");
        assert!(reload_err.contains("proxy listener identity is unknown"));
        assert!(inflight_err.contains("proxy listener identity is unknown"));

        // Non-parking held through the joined failure: editor stayed mounted.
        assert_eq!(main.url().unwrap(), remote_url);
        assert_ne!(main.url().unwrap(), computers_unavailable_url());
        assert_eq!(state.committed_url(), Some(remote_url));
        assert!(!state.is_computers_error_page());
        assert_eq!(
            park_dispatches.load(Ordering::Acquire),
            0,
            "joined non-parking reload failure must not schedule listener-failure parking"
        );
        *state.main_thread_dispatch_hook.lock().unwrap() = None;
        assert_eq!(
            state.recovery_runs.load(Ordering::Acquire),
            1,
            "reload must join the existing recovery run instead of spawning a second one"
        );

        state.cancel_listener_recovery();
    }

    #[tokio::test]
    async fn android_close_window_five_step_schedule_emits_exactly_one_delete_after_computers_visible(
    ) {
        use std::sync::atomic::AtomicUsize;

        let delete_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits_r = Arc::clone(&delete_hits);
        let router = axum::Router::new().route(
            "/api/library/windows/{wid}",
            axum::routing::delete(move || {
                let hits = Arc::clone(&delete_hits_r);
                async move {
                    hits.fetch_add(1, Ordering::AcqRel);
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let origin_a = format!("http://{addr}");

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        state.devservers.set(
            "dev-5step".into(),
            devserver::direct_conn(&origin_a, "tok-a").unwrap(),
        );
        state.devserver_feed.register_windows(
            "dev-5step".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                sample_remote_record("lib-5s", "w-5s", chan_server::WindowKind::Workspace),
            ]))),
        );
        let remote_a_with_token: url::Url = format!("{origin_a}/notes?w=w-5s&lib=lib-5s&t=tok-a")
            .parse()
            .unwrap();
        let remote_a_stripped: url::Url = format!("{origin_a}/notes?w=w-5s&lib=lib-5s")
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_a_with_token.as_str());
        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_bound_for_test.lock().unwrap() = Some(std::time::Duration::from_secs(5));

        // Step 1 & 2: Start(A?t=tok), Visible(A) (after SPA stripped ?t=).
        on_android_page_started(app.handle(), 1, remote_a_with_token.as_str());
        on_android_commit_visible(app.handle(), 1, remote_a_stripped.as_str());
        assert_eq!(state.committed_url(), Some(remote_a_stripped.clone()));
        close_preflight::close_preflight_register_impl(&state, "doc-5s".into(), 1, true, None)
            .unwrap();

        let mut preflight_rx = state.close_preflight.tap_preflight_events();
        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let state_responder = Arc::clone(&state);
        let responder = tokio::spawn(async move {
            let ev = preflight_rx.recv().await.unwrap();
            close_preflight::close_preflight_ack_impl(&state_responder, &ev.request_id, "doc-5s")
                .unwrap();
            close_preflight::close_preflight_report_impl(
                &state_responder,
                clean_preflight_report(&ev.request_id, "doc-5s", "clean", 1),
            )
            .unwrap();
            let freeze = finalize_rx.recv().await.unwrap();
            close_preflight::close_preflight_finalized_impl(
                &state_responder,
                close_preflight::ClosePreflightFinalized {
                    operation_id: freeze.operation_id,
                    request_id: freeze.request_id,
                    document_id: "doc-5s".into(),
                    status: close_preflight::FinalizeStatus::FrozenOk,
                    short_lease_disarmed: true,
                    verified_targets: Vec::new(),
                    updated_report: None,
                    reasons: Vec::new(),
                },
            )
            .unwrap();
            let cp = finalize_rx.recv().await.unwrap();
            assert_eq!(cp.action, close_preflight::FinalizeAction::CommitPoint);
        });

        let dispatch_wait = state.pending_dispatch_notify.notified();
        let main_for_close = main.clone();
        let state_for_close = Arc::clone(&state);
        let close_task = tokio::spawn(async move {
            request_close_window_impl(&main_for_close, &state_for_close).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), dispatch_wait)
            .await
            .expect("close staged Computers departure");
        responder.await.unwrap();

        let computers_url = main.url().unwrap();
        assert!(computers_url
            .query_pairs()
            .any(|(k, _)| k == close_preflight::LAUNCHER_DISPATCH_PARAM));

        // Step 3: Start(Computers).
        on_android_page_started(app.handle(), 2, computers_url.as_str());
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);
        assert!(state.has_pending_navigation());

        // Step 4: Finish(A) (stripped ?t=, original seq 1) arrives late.
        on_android_page_finished(app.handle(), 1, remote_a_stripped.as_str());
        assert!(
            state.has_pending_navigation(),
            "late Finish(A) must leave Computers departure pending"
        );
        assert_eq!(
            delete_hits.load(Ordering::Acquire),
            0,
            "late Finish(A) must not trigger premature DELETE"
        );

        // Step 5: Visible(Computers) proves replacement and authorizes exactly one DELETE.
        on_android_commit_visible(app.handle(), 2, computers_url.as_str());
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), close_task)
            .await
            .expect("close finishes after Visible(Computers)")
            .unwrap()
            .unwrap();
        assert_eq!(outcome, close_preflight::MobileLeaveOutcome::Navigated);
        assert_eq!(delete_hits.load(Ordering::Acquire), 1);
        let gen_computers = state.committed_gen();

        // Trailing Finish(Computers) with already-committed seq 2 is a no-op.
        on_android_page_finished(app.handle(), 2, computers_url.as_str());
        assert_eq!(state.committed_gen(), gen_computers);
        assert_eq!(delete_hits.load(Ordering::Acquire), 1);

        server.abort();
    }

    #[tokio::test]
    async fn android_close_window_rejects_unmatched_stale_marker_and_unstarted_visible_with_zero_delete(
    ) {
        use std::sync::atomic::AtomicUsize;

        let delete_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits_r = Arc::clone(&delete_hits);
        let router = axum::Router::new().route(
            "/api/library/windows/{wid}",
            axum::routing::delete(move || {
                let hits = Arc::clone(&delete_hits_r);
                async move {
                    hits.fetch_add(1, Ordering::AcqRel);
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let origin_a = format!("http://{addr}");

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let bare_home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        state.devservers.set(
            "dev-stale-cb".into(),
            devserver::direct_conn(&origin_a, "tok-a").unwrap(),
        );
        state.devserver_feed.register_windows(
            "dev-stale-cb".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                sample_remote_record("lib-scb", "w-scb", chan_server::WindowKind::Workspace),
            ]))),
        );
        let remote_a: url::Url = format!("{origin_a}/notes?w=w-scb&lib=lib-scb&t=tok-a")
            .parse()
            .unwrap();
        let remote_a_stripped: url::Url = format!("{origin_a}/notes?w=w-scb&lib=lib-scb")
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_a.as_str());
        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_bound_for_test.lock().unwrap() = Some(std::time::Duration::from_secs(5));

        on_android_page_started(app.handle(), 1, remote_a.as_str());
        on_android_commit_visible(app.handle(), 1, remote_a_stripped.as_str());
        let gen_a = state.committed_gen();
        // An unmatched stripped-?t= finish when pending is None and no active
        // load exists must not bump committed_gen as an organic commit.
        on_android_page_finished(app.handle(), 99, remote_a_stripped.as_str());
        assert_eq!(state.committed_gen(), gen_a);
        close_preflight::record_native_vocabulary(&state, None);

        let dispatch_wait = state.pending_dispatch_notify.notified();
        let main_for_close = main.clone();
        let state_for_close = Arc::clone(&state);
        let close_task = tokio::spawn(async move {
            request_close_window_impl(&main_for_close, &state_for_close).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), dispatch_wait)
            .await
            .expect("close staged Computers departure");

        let dispatched_home = main.url().unwrap();
        let mut stale_marker_home = bare_home.clone();
        stale_marker_home
            .query_pairs_mut()
            .append_pair(close_preflight::LAUNCHER_DISPATCH_PARAM, "999");

        // 1. Ambiguous/unmatched sentinel seq 0 must be ignored.
        on_android_commit_visible(app.handle(), 0, dispatched_home.as_str());
        on_android_page_finished(app.handle(), 0, dispatched_home.as_str());
        assert!(state.has_pending_navigation());
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);

        // 2. Visible callback for Computers BEFORE any matching onPageStarted
        // for this dispatch must be ignored.
        on_android_commit_visible(app.handle(), 2, dispatched_home.as_str());
        assert!(state.has_pending_navigation());
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);

        // 3. Stale bare launcher URL (missing dispatch marker) and wrong-marker
        // launcher URL must never satisfy this close departure.
        on_android_page_started(app.handle(), 2, dispatched_home.as_str());
        on_android_commit_visible(app.handle(), 2, bare_home.as_str());
        on_android_page_finished(app.handle(), 2, bare_home.as_str());
        on_android_commit_visible(app.handle(), 2, stale_marker_home.as_str());
        on_android_page_finished(app.handle(), 2, stale_marker_home.as_str());
        assert!(state.has_pending_navigation());
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);

        // Fail the pending departure cleanly and verify zero DELETE occurred.
        on_android_main_frame_error(app.handle(), 2, Some(dispatched_home.as_str()), -6, false);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), close_task)
            .await
            .expect("close returns after error")
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome,
            close_preflight::MobileLeaveOutcome::stayed("departure_failed")
        );
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);
        assert_eq!(state.committed_gen(), gen_a);

        server.abort();
    }

    #[tokio::test]
    async fn mobile_departure_timeout_failed_ui_post_and_failed_stop_refuse_delete_and_retain_ownership(
    ) {
        use std::sync::atomic::AtomicUsize;

        let delete_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits_r = Arc::clone(&delete_hits);
        let router = axum::Router::new().route(
            "/api/library/windows/{wid}",
            axum::routing::delete(move || {
                let hits = Arc::clone(&delete_hits_r);
                async move {
                    hits.fetch_add(1, Ordering::AcqRel);
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let origin = format!("http://{addr}");

        // Part A: failed UI post (run_on_main_thread returns Err) after Android
        // start observed before timeout refuses DELETE immediately and retains
        // pending ownership without resuming edits while the load is active.
        {
            let (_dir, state) = test_state();
            let (_library, _notify) = install_test_embedded(&state).await;
            state.listeners_proved.store(true, Ordering::Release);
            let fake = Arc::new(platform::FakePlatform::default());
            let _ = state.platform.set(Arc::clone(&fake) as _);
            let app = runtime_capability::tests::mock_mobile_app();
            app.manage(Arc::clone(&state));
            state.devservers.set(
                "dev-exp-post".into(),
                devserver::direct_conn(&origin, "tok").unwrap(),
            );
            state.devserver_feed.register_windows(
                "dev-exp-post".into(),
                Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                    sample_remote_record("lib-ep", "w-ep", chan_server::WindowKind::Workspace),
                ]))),
            );
            let remote_url: url::Url = format!("{origin}/notes?w=w-ep&lib=lib-ep").parse().unwrap();
            let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
            state.set_committed_url_for_test(Some(remote_url.clone()));
            close_preflight::close_preflight_register_impl(&state, "doc-ep".into(), 1, true, None)
                .unwrap();

            state.set_defer_mock_commit_for_test(true);
            *state.uncommitted_bound_for_test.lock().unwrap() =
                Some(std::time::Duration::from_millis(80));

            let mut preflight_rx = state.close_preflight.tap_preflight_events();
            let mut finalize_rx = state.close_preflight.tap_finalize_events();
            let state_r = Arc::clone(&state);
            let responder = tokio::spawn(async move {
                let ev = preflight_rx.recv().await.unwrap();
                close_preflight::close_preflight_ack_impl(&state_r, &ev.request_id, "doc-ep")
                    .unwrap();
                close_preflight::close_preflight_report_impl(
                    &state_r,
                    clean_preflight_report(&ev.request_id, "doc-ep", "clean", 1),
                )
                .unwrap();
                let freeze = finalize_rx.recv().await.unwrap();
                close_preflight::close_preflight_finalized_impl(
                    &state_r,
                    close_preflight::ClosePreflightFinalized {
                        operation_id: freeze.operation_id.clone(),
                        request_id: freeze.request_id,
                        document_id: "doc-ep".into(),
                        status: close_preflight::FinalizeStatus::FrozenOk,
                        short_lease_disarmed: true,
                        verified_targets: Vec::new(),
                        updated_report: None,
                        reasons: Vec::new(),
                    },
                )
                .unwrap();
                let cp = finalize_rx.recv().await.unwrap();
                assert_eq!(cp.action, close_preflight::FinalizeAction::CommitPoint);
                (finalize_rx, freeze.operation_id)
            });

            let dispatch_wait = state.pending_dispatch_notify.notified();
            let main_c = main.clone();
            let state_c = Arc::clone(&state);
            let close_task =
                tokio::spawn(async move { request_close_window_impl(&main_c, &state_c).await });
            tokio::time::timeout(std::time::Duration::from_secs(2), dispatch_wait)
                .await
                .expect("close staged Computers departure");
            let (mut finalize_rx, op_id) = responder.await.unwrap();

            // Observe onPageStarted before timeout, then fail UI posting for expiry.
            let computers_url = main.url().unwrap();
            on_android_page_started(app.handle(), 2, computers_url.as_str());
            let post_attempted = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let post_notify = Arc::new(tokio::sync::Notify::new());
            {
                let attempted = Arc::clone(&post_attempted);
                let notify = Arc::clone(&post_notify);
                *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |_job| {
                    attempted.store(true, Ordering::Release);
                    notify.notify_one();
                    Err("main thread queue full".into())
                }));
            }

            let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), close_task)
                .await
                .expect("close returns departure_timeout immediately on failed UI post")
                .unwrap()
                .unwrap();
            if !post_attempted.load(Ordering::Acquire) {
                tokio::time::timeout(std::time::Duration::from_secs(2), post_notify.notified())
                    .await
                    .expect("expiry attempted UI post");
            }
            *state.main_thread_dispatch_hook.lock().unwrap() = None;
            assert_eq!(
                outcome,
                close_preflight::MobileLeaveOutcome::stayed("departure_timeout")
            );
            assert_eq!(delete_hits.load(Ordering::Acquire), 0);
            assert!(
                state.has_pending_navigation(),
                "failed UI post must retain pending expiry ownership"
            );
            assert!(
                state
                    .navigation_lock
                    .lock()
                    .unwrap()
                    .pending
                    .as_ref()
                    .is_some_and(
                        |p| p.expired && p.recovery_ops.iter().any(|op| op.operation_id == op_id)
                    ),
                "retained expired pending ticket must keep recovery_ops"
            );
            assert!(
                finalize_rx.try_recv().is_err(),
                "must not resume editing while timed-out load stop was not proved"
            );
        }

        // Part B: failed stop_webview_loading after start observed before
        // timeout refuses DELETE immediately and retains pending ownership
        // until terminal error proves the page survived.
        {
            let (_dir, state) = test_state();
            let (_library, _notify) = install_test_embedded(&state).await;
            state.listeners_proved.store(true, Ordering::Release);
            let fake = Arc::new(platform::FakePlatform::default());
            fake.fail_stop.store(true, Ordering::Release);
            let _ = state.platform.set(Arc::clone(&fake) as _);
            let app = runtime_capability::tests::mock_mobile_app();
            app.manage(Arc::clone(&state));
            state.devservers.set(
                "dev-exp-stop".into(),
                devserver::direct_conn(&origin, "tok").unwrap(),
            );
            state.devserver_feed.register_windows(
                "dev-exp-stop".into(),
                Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                    sample_remote_record("lib-es", "w-es", chan_server::WindowKind::Workspace),
                ]))),
            );
            let remote_url: url::Url = format!("{origin}/notes?w=w-es&lib=lib-es").parse().unwrap();
            let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
            state.set_committed_url_for_test(Some(remote_url.clone()));
            close_preflight::close_preflight_register_impl(&state, "doc-es".into(), 1, true, None)
                .unwrap();

            state.set_defer_mock_commit_for_test(true);
            *state.uncommitted_bound_for_test.lock().unwrap() =
                Some(std::time::Duration::from_millis(80));

            let mut preflight_rx = state.close_preflight.tap_preflight_events();
            let mut finalize_rx = state.close_preflight.tap_finalize_events();
            let state_r = Arc::clone(&state);
            let responder = tokio::spawn(async move {
                let ev = preflight_rx.recv().await.unwrap();
                close_preflight::close_preflight_ack_impl(&state_r, &ev.request_id, "doc-es")
                    .unwrap();
                close_preflight::close_preflight_report_impl(
                    &state_r,
                    clean_preflight_report(&ev.request_id, "doc-es", "clean", 1),
                )
                .unwrap();
                let freeze = finalize_rx.recv().await.unwrap();
                close_preflight::close_preflight_finalized_impl(
                    &state_r,
                    close_preflight::ClosePreflightFinalized {
                        operation_id: freeze.operation_id.clone(),
                        request_id: freeze.request_id,
                        document_id: "doc-es".into(),
                        status: close_preflight::FinalizeStatus::FrozenOk,
                        short_lease_disarmed: true,
                        verified_targets: Vec::new(),
                        updated_report: None,
                        reasons: Vec::new(),
                    },
                )
                .unwrap();
                let cp = finalize_rx.recv().await.unwrap();
                assert_eq!(cp.action, close_preflight::FinalizeAction::CommitPoint);
                (finalize_rx, freeze.operation_id)
            });

            let dispatch_wait = state.pending_dispatch_notify.notified();
            let main_c = main.clone();
            let state_c = Arc::clone(&state);
            let close_task =
                tokio::spawn(async move { request_close_window_impl(&main_c, &state_c).await });
            tokio::time::timeout(std::time::Duration::from_secs(2), dispatch_wait)
                .await
                .expect("close staged Computers departure");
            let (mut finalize_rx, op_id) = responder.await.unwrap();

            let computers_url = main.url().unwrap();
            on_android_page_started(app.handle(), 4, computers_url.as_str());

            let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), close_task)
                .await
                .expect("close returns departure_timeout immediately on failed stop")
                .unwrap()
                .unwrap();
            assert_eq!(
                outcome,
                close_preflight::MobileLeaveOutcome::stayed("departure_timeout")
            );
            assert_eq!(delete_hits.load(Ordering::Acquire), 0);
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    let stopped = fake
                        .calls
                        .lock()
                        .unwrap()
                        .contains(&"stop:main".to_string());
                    let stop_settled = state
                        .navigation_lock
                        .lock()
                        .unwrap()
                        .stopping_dispatch
                        .is_none();
                    if stopped && stop_settled {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("expiry UI stop attempt ran and settled");
            assert!(
                state.has_pending_navigation(),
                "failed stop_webview_loading must retain pending ownership"
            );
            assert!(
                finalize_rx.try_recv().is_err(),
                "must not restore surviving page before load stop or terminal error"
            );

            // Once a terminal error finally proves the unstopped load failed,
            // the retained recovery_op restores cleanly and clears pending.
            on_android_main_frame_error(app.handle(), 4, Some(computers_url.as_str()), -6, false);
            assert!(!state.has_pending_navigation());
            let restore =
                tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
                    .await
                    .expect("terminal error after failed stop dispatches resume_and_restore")
                    .unwrap();
            assert_eq!(
                restore.action,
                close_preflight::FinalizeAction::ResumeAndRestore
            );
            assert_eq!(restore.operation_id, op_id);
        }

        server.abort();
    }

    #[tokio::test]
    async fn mobile_departure_timeout_watermark_rejects_post_stop_stale_callbacks_and_allows_surviving_reregister(
    ) {
        use std::sync::atomic::AtomicUsize;

        let delete_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits_r = Arc::clone(&delete_hits);
        let router = axum::Router::new().route(
            "/api/library/windows/{wid}",
            axum::routing::delete(move || {
                let hits = Arc::clone(&delete_hits_r);
                async move {
                    hits.fetch_add(1, Ordering::AcqRel);
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let origin = format!("http://{addr}");

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        state.devservers.set(
            "dev-wm".into(),
            devserver::direct_conn(&origin, "tok").unwrap(),
        );
        state.devserver_feed.register_windows(
            "dev-wm".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                sample_remote_record("lib-wm", "w-wm", chan_server::WindowKind::Workspace),
            ]))),
        );
        let remote_url: url::Url = format!("{origin}/notes?w=w-wm&lib=lib-wm").parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url.clone()));
        let gen_a = state.committed_gen();
        close_preflight::close_preflight_register_impl(&state, "doc-wm".into(), 1, true, None)
            .unwrap();

        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_bound_for_test.lock().unwrap() =
            Some(std::time::Duration::from_millis(80));

        let mut preflight_rx = state.close_preflight.tap_preflight_events();
        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let state_r = Arc::clone(&state);
        let responder = tokio::spawn(async move {
            let ev = preflight_rx.recv().await.unwrap();
            close_preflight::close_preflight_ack_impl(&state_r, &ev.request_id, "doc-wm").unwrap();
            close_preflight::close_preflight_report_impl(
                &state_r,
                clean_preflight_report(&ev.request_id, "doc-wm", "clean", 1),
            )
            .unwrap();
            let freeze = finalize_rx.recv().await.unwrap();
            close_preflight::close_preflight_finalized_impl(
                &state_r,
                close_preflight::ClosePreflightFinalized {
                    operation_id: freeze.operation_id,
                    request_id: freeze.request_id,
                    document_id: "doc-wm".into(),
                    status: close_preflight::FinalizeStatus::FrozenOk,
                    short_lease_disarmed: true,
                    verified_targets: Vec::new(),
                    updated_report: None,
                    reasons: Vec::new(),
                },
            )
            .unwrap();
            let cp = finalize_rx.recv().await.unwrap();
            assert_eq!(cp.action, close_preflight::FinalizeAction::CommitPoint);
            finalize_rx
        });

        let dispatch_wait = state.pending_dispatch_notify.notified();
        let main_c = main.clone();
        let state_c = Arc::clone(&state);
        let close_task =
            tokio::spawn(async move { request_close_window_impl(&main_c, &state_c).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), dispatch_wait)
            .await
            .expect("close staged Computers departure");
        let mut finalize_rx = responder.await.unwrap();

        let computers_url = main.url().unwrap();
        on_android_page_started(app.handle(), 5, computers_url.as_str());

        // Deliver synchronous stale callbacks INSIDE stop_webview_loading to
        // prove the watermark is recorded strictly BEFORE stopLoading() runs.
        let app_in_stop = app.handle().clone();
        let computers_in_stop = computers_url.clone();
        *fake.on_stop_webview_loading.lock().unwrap() = Some(Arc::new(move |_label| {
            on_android_commit_visible(&app_in_stop, 5, computers_in_stop.as_str());
            on_android_page_finished(&app_in_stop, 5, computers_in_stop.as_str());
            Ok(())
        }));

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), close_task)
            .await
            .expect("close returns departure_timeout")
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome,
            close_preflight::MobileLeaveOutcome::stayed("departure_timeout")
        );
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);

        let restore = tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
            .await
            .expect("resume_and_restore sent after successful stop")
            .unwrap();
        *fake.on_stop_webview_loading.lock().unwrap() = None;
        assert_eq!(
            restore.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        assert_eq!(state.committed_url(), Some(remote_url.clone()));
        assert_eq!(state.committed_gen(), gen_a);
        assert!(!state.has_pending_navigation());

        // Post-stop stale callbacks <= watermark (seq 5) are rejected cleanly.
        on_android_commit_visible(app.handle(), 5, computers_url.as_str());
        on_android_page_finished(app.handle(), 5, computers_url.as_str());
        assert_eq!(state.committed_url(), Some(remote_url));
        assert_eq!(state.committed_gen(), gen_a);

        // Associated android_active_load (seq 5) was cleared, so surviving page
        // registration executes directly against committed state instead of
        // being buffered into an abandoned load.
        assert!(
            state
                .navigation_lock
                .lock()
                .unwrap()
                .android_active_load
                .is_none(),
            "expired dispatch's android_active_load must be cleared on stop"
        );
        close_preflight::close_preflight_register_impl(&state, "doc-wm".into(), 1, true, None)
            .expect("surviving page re-registration succeeds directly after timeout");

        // Verify selective clearing: failing an older dispatch never clears a
        // newer unrelated android_active_load (seq 6).
        let other_url: url::Url = format!("{origin}/notes?w=w-other&lib=lib-wm")
            .parse()
            .unwrap();
        let d_other = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            computers_url.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta::default(),
        )
        .unwrap();
        on_android_page_started(app.handle(), 6, other_url.as_str());
        assert!(fail_pending_navigation_with_timeout(
            app.handle(),
            &state,
            d_other,
            true
        ));
        assert_eq!(
            state
                .navigation_lock
                .lock()
                .unwrap()
                .android_active_load
                .as_ref()
                .map(|a| a.load_seq),
            Some(6),
            "failing an expired dispatch must not clear a newer unrelated android_active_load"
        );

        server.abort();
    }

    #[tokio::test]
    async fn revoked_pending_same_origin_reload_commit_before_stop_selected_is_rejected_and_sent_home(
    ) {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let origin = "https://revoked-reload.example";
        let page: url::Url = format!("{origin}/notes?w=w-rev").parse().unwrap();
        let id = "gw:aabbccdd:alice:dev-rev";
        state
            .devservers
            .set(id.into(), devserver::direct_conn(origin, "tok").unwrap());
        let main = runtime_capability::tests::window_at(&app, "main", page.as_str());
        let policy_gen = state.native_policy_generation(id);

        // Commit initial WireGuard page, then stage a pending same-origin reload.
        close_preflight::stage_pending_navigation_core(
            &state,
            page.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_selected_wireguard: Some(state::StagedWireguardSelection {
                    id: id.into(),
                    origin: origin.into(),
                    generation: policy_gen,
                }),
                target_last_remote_origin: Some((origin.into(), id.into())),
                ..Default::default()
            },
        )
        .unwrap();
        let init = close_preflight::apply_commit_navigation_core(&state, &page, None);
        assert!(init.committed && !init.off_list);

        state.set_defer_mock_commit_for_test(true);
        let _reload_dispatch = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            page.clone(),
            state::NavigationClaim::Force,
            staged_meta_for_remote_reload(&state, &page, None),
        )
        .unwrap();

        // Hold stop_selected's UI closure while full retirement runs.
        type QueuedJob = Box<dyn FnOnce() + Send + 'static>;
        let queued_stop: Arc<Mutex<Option<QueuedJob>>> = Arc::new(Mutex::new(None));
        {
            let slot = Arc::clone(&queued_stop);
            *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
                *slot.lock().unwrap() = Some(job);
                Ok(())
            }));
        }
        state.devservers.remove(id);
        state.bump_native_policy_generation(id);
        wireguard::stop_selected(app.handle(), &state, id);
        *state.main_thread_dispatch_hook.lock().unwrap() = None;

        // Even if committed.last_remote_origin were still parked, a revoked
        // pending reload committing BEFORE stop_selected runs on the UI thread
        // must be rejected as off_list and send main home.
        state.set_committed_last_remote_origin(Some((origin.into(), id.into())));
        state.set_defer_mock_commit_for_test(false);
        let res = close_preflight::apply_commit_navigation_core(&state, &page, None);
        assert!(
            res.committed && res.off_list,
            "revoked pending same-origin reload must be rejected before parked-origin exception"
        );
        assert!(state.last_remote_origin_snapshot().is_none());

        // Repeat through commit_navigation so send_main_home runs end-to-end.
        state.set_committed_url_for_test(Some(page.clone()));
        state.set_committed_last_remote_origin(Some((origin.into(), id.into())));
        close_preflight::stage_pending_navigation_core(
            &state,
            page.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_selected_wireguard: Some(state::StagedWireguardSelection {
                    id: id.into(),
                    origin: origin.into(),
                    generation: state.native_policy_generation(id),
                }),
                target_last_remote_origin: Some((origin.into(), id.into())),
                ..Default::default()
            },
        )
        .unwrap();
        let _ = state.take_selected_wireguard_for(id);
        assert!(commit_navigation(app.handle(), &state, &page, None));
        assert!(
            same_page(&main.url().unwrap(), &home),
            "revoked pending reload commit must send main home before stop_selected runs"
        );

        // Running the delayed stop_selected closure later is a safe no-op.
        if let Some(job) = queued_stop.lock().unwrap().take() {
            job();
        }
        assert!(same_page(&main.url().unwrap(), &home));
    }

    #[tokio::test]
    async fn committed_only_organic_same_origin_commit_during_policy_changed_retirement_is_rejected_and_sent_home(
    ) {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let gw_id = "gw-11223344";
        let synth_id = gateway::synthesized_row_id(gw_id, "alice", "dev-pol");
        let origin = "https://policy-retire.example";
        let page1: url::Url = format!("{origin}/notes?w=w-1").parse().unwrap();
        let page2: url::Url = format!("{origin}/notes?w=w-2").parse().unwrap();

        let setup_committed = |state: &Arc<AppState>, main: &tauri::WebviewWindow<_>| {
            state.devservers.set(
                synth_id.clone(),
                devserver::direct_conn(origin, "tok").unwrap(),
            );
            main.navigate(page1.clone()).unwrap();
            let gen = state.native_policy_generation(&synth_id);
            close_preflight::stage_pending_navigation_core(
                state,
                page1.clone(),
                state::NavigationClaim::Force,
                state::StagedNavigationMeta {
                    target_selected_wireguard: Some(state::StagedWireguardSelection {
                        id: synth_id.clone(),
                        origin: origin.into(),
                        generation: gen,
                    }),
                    target_last_remote_origin: Some((origin.into(), synth_id.clone())),
                    ..Default::default()
                },
            )
            .unwrap();
            let committed = close_preflight::apply_commit_navigation_core(state, &page1, None);
            assert!(committed.committed && !committed.off_list);
        };

        let main = runtime_capability::tests::window_at(&app, "main", page1.as_str());

        // Control: RestartOnly (reconnect-in-place) keeps parked origin intact.
        setup_committed(&state, &main);
        wireguard::invalidate_native(
            app.handle(),
            &state,
            gw_id,
            wireguard::RouteChange::RestartOnly,
        );
        assert_eq!(
            state.last_remote_origin_snapshot(),
            Some((origin.into(), synth_id.clone())),
            "RestartOnly must preserve committed last_remote_origin for reconnect-in-place"
        );
        assert!(state.selected_wireguard_snapshot().is_some());

        // PolicyChanged full retirement: hold stop_selected's UI closure so an
        // organic same-origin commit races in before stop_selected runs.
        setup_committed(&state, &main);
        type QueuedJob = Box<dyn FnOnce() + Send + 'static>;
        let queued_stop: Arc<Mutex<Option<QueuedJob>>> = Arc::new(Mutex::new(None));
        {
            let slot = Arc::clone(&queued_stop);
            *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
                *slot.lock().unwrap() = Some(job);
                Ok(())
            }));
        }
        wireguard::invalidate_native(
            app.handle(),
            &state,
            gw_id,
            wireguard::RouteChange::PolicyChanged,
        );
        *state.main_thread_dispatch_hook.lock().unwrap() = None;
        assert!(
            state.last_remote_origin_snapshot().is_none(),
            "PolicyChanged must clear committed last_remote_origin immediately"
        );

        // Organic same-origin commit arriving before queued stop_selected runs
        // must be rejected as off_list and send main home.
        let organic = close_preflight::apply_commit_navigation_core(&state, &page2, None);
        assert!(
            organic.committed && organic.off_list,
            "organic same-origin commit during PolicyChanged retirement must be off_list"
        );
        assert!(commit_navigation(app.handle(), &state, &page2, None));
        assert!(same_page(&main.url().unwrap(), &home));

        if let Some(job) = queued_stop.lock().unwrap().take() {
            job();
        }
        assert!(same_page(&main.url().unwrap(), &home));
    }

    #[tokio::test]
    async fn committed_only_organic_same_origin_commit_during_direct_retirement_is_rejected_and_sent_home(
    ) {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let dev_id = "dev-direct-retire";
        let origin = "https://direct-retire.example";
        let conn = devserver::direct_conn(origin, "tok").unwrap();
        let page1: url::Url = format!("{origin}/notes?w=w-1").parse().unwrap();
        let page2: url::Url = format!("{origin}/notes?w=w-2").parse().unwrap();

        state.devservers.set(dev_id.into(), conn.clone());
        let main = runtime_capability::tests::window_at(&app, "main", page1.as_str());
        close_preflight::stage_pending_navigation_core(
            &state,
            page1.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_last_remote_origin: Some((origin.into(), dev_id.into())),
                ..Default::default()
            },
        )
        .unwrap();
        let committed = close_preflight::apply_commit_navigation_core(&state, &page1, None);
        assert!(committed.committed && !committed.off_list);
        assert!(state.selected_wireguard_snapshot().is_none());
        assert_eq!(
            state.last_remote_origin_snapshot(),
            Some((origin.into(), dev_id.into()))
        );

        // Hold leave_retired_connection's queued UI turn so an organic
        // same-origin commit races in before the UI retirement closure runs.
        type QueuedJob = Box<dyn FnOnce() + Send + 'static>;
        let queued_retire: Arc<Mutex<Option<QueuedJob>>> = Arc::new(Mutex::new(None));
        {
            let slot = Arc::clone(&queued_retire);
            *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
                *slot.lock().unwrap() = Some(job);
                Ok(())
            }));
        }
        state.devservers.remove(dev_id);
        navigation::leave_retired_connection(app.handle(), &state, dev_id, Some(&conn));
        *state.main_thread_dispatch_hook.lock().unwrap() = None;
        assert!(
            state.last_remote_origin_snapshot().is_none(),
            "direct retirement must clear committed last_remote_origin immediately"
        );

        // Organic same-origin commit arriving before queued UI turn runs must
        // be rejected as off_list and send main home.
        let organic = close_preflight::apply_commit_navigation_core(&state, &page2, None);
        assert!(
            organic.committed && organic.off_list,
            "organic same-origin commit during direct retirement must be off_list"
        );
        assert!(commit_navigation(app.handle(), &state, &page2, None));
        assert!(same_page(&main.url().unwrap(), &home));

        let retire_job = queued_retire
            .lock()
            .unwrap()
            .take()
            .expect("leave_retired_connection queued UI turn");
        retire_job();
        assert!(same_page(&main.url().unwrap(), &home));
    }

    #[tokio::test]
    async fn pending_only_direct_retirement_racing_successor_dispatch_never_stops_successor() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let origin_old = "https://direct-old.example";
        let origin_new = "https://direct-new.example";
        let conn_old = devserver::direct_conn(origin_old, "tok-old").unwrap();
        let conn_new = devserver::direct_conn(origin_new, "tok-new").unwrap();
        state.devservers.set("dev-old".into(), conn_old.clone());
        state.devservers.set("dev-new".into(), conn_new);

        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        state.set_committed_url_for_test(Some(home));
        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_bound_for_test.lock().unwrap() = Some(std::time::Duration::from_secs(5));

        // Stage pending-only direct load N1 to dev-old while committed page is launcher.
        let url_old: url::Url = format!("{origin_old}/notes?w=w-old").parse().unwrap();
        let _n1 = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            url_old,
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_last_remote_origin: Some((origin_old.into(), "dev-old".into())),
                ..Default::default()
            },
        )
        .unwrap();

        // Capture leave_retired_connection's queued UI turn before it runs.
        type QueuedJob = Box<dyn FnOnce() + Send + 'static>;
        let queued_retire: Arc<Mutex<Option<QueuedJob>>> = Arc::new(Mutex::new(None));
        {
            let slot = Arc::clone(&queued_retire);
            *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
                *slot.lock().unwrap() = Some(job);
                Ok(())
            }));
        }
        state.devservers.remove("dev-old");
        navigation::leave_retired_connection(app.handle(), &state, "dev-old", Some(&conn_old));
        *state.main_thread_dispatch_hook.lock().unwrap() = None;

        // Before the queued retirement turn runs, successor dispatch N2 stages
        // for a different live devserver dev-new.
        let url_new: url::Url = format!("{origin_new}/notes?w=w-new").parse().unwrap();
        let n2 = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            url_new.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_last_remote_origin: Some((origin_new.into(), "dev-new".into())),
                ..Default::default()
            },
        )
        .unwrap();

        // Execute the stale retirement UI turn: it must see N2 != N1 and
        // invoke ZERO stop_webview_loading calls and NOT fail N2.
        let retire_job = queued_retire
            .lock()
            .unwrap()
            .take()
            .expect("leave_retired_connection queued UI turn");
        retire_job();

        assert!(
            !fake.calls.lock().unwrap().iter().any(|c| c == "stop:main"),
            "stale pending-only retirement must never stop successor dispatch N2"
        );
        assert_eq!(
            state
                .navigation_lock
                .lock()
                .unwrap()
                .pending
                .as_ref()
                .map(|p| p.dispatch_id),
            Some(n2),
            "successor dispatch N2 must remain pending"
        );

        // N2 commits cleanly.
        assert!(commit_navigation(app.handle(), &state, &url_new, None));
        assert_eq!(state.committed_url(), Some(url_new));
        assert_eq!(
            state.last_remote_origin_snapshot(),
            Some((origin_new.into(), "dev-new".into()))
        );
    }

    #[tokio::test]
    async fn forced_home_supersession_immediately_after_commit_discard_reply_adopts_recovery_op_on_commit_and_failure(
    ) {
        for home_fails_provisionally in [false, true] {
            let (_dir, state) = test_state();
            let (_library, _notify) = install_test_embedded(&state).await;
            state.listeners_proved.store(true, Ordering::Release);
            let home = mobile_auth::mobile_launcher_url(&state).unwrap();
            let app = runtime_capability::tests::mock_mobile_app();
            app.manage(Arc::clone(&state));

            let origin = "https://handoff-gap.example";
            let remote_a: url::Url = format!("{origin}/notes?w=w-gap&lib=lib-gap")
                .parse()
                .unwrap();
            let remote_b: url::Url = format!("{origin}/notes?w=w-other&lib=lib-gap")
                .parse()
                .unwrap();
            let main = runtime_capability::tests::window_at(&app, "main", remote_a.as_str());
            state.set_committed_url_for_test(Some(remote_a.clone()));
            close_preflight::close_preflight_register_impl(&state, "doc-gap".into(), 1, true, None)
                .unwrap();
            let ticket_a = state.capture_navigation_ticket();

            let mut finalize_rx = state.close_preflight.tap_finalize_events();
            let approved_discard = close_preflight::ApprovedMobilePreflight {
                committed_gen: ticket_a.page_generation,
                native_incarnation: state.native_incarnation(),
                document_id: "doc-gap".into(),
                decision: close_preflight::ClosePreflightDecision::Discard,
                report: clean_preflight_report("req-gap", "doc-gap", "discard", 1),
                action: close_preflight::ClosePreflightAction::SwitchWindow,
                drain_ms: close_preflight::NORMAL_DRAIN_MS,
            };
            let prepare_task = tokio::spawn({
                let state_c = Arc::clone(&state);
                let main_c = main.clone();
                async move {
                    close_preflight::run_mobile_commit_prepare(
                        &state_c,
                        &main_c,
                        approved_discard,
                        close_preflight::ActiveTransferKind::None,
                    )
                    .await
                }
            });

            let freeze =
                tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
                    .await
                    .expect("freeze_and_verify dispatched")
                    .unwrap();
            let before_discard = std::time::Instant::now();
            close_preflight::close_preflight_finalized_impl(
                &state,
                close_preflight::ClosePreflightFinalized {
                    operation_id: freeze.operation_id.clone(),
                    request_id: freeze.request_id,
                    document_id: "doc-gap".into(),
                    status: close_preflight::FinalizeStatus::FrozenOk,
                    short_lease_disarmed: false,
                    verified_targets: vec![close_preflight::VerifiedTarget {
                        tab_id: "t1".into(),
                        tab_lifetime_id: "lt1".into(),
                        local_edit_revision: 1,
                        copy_id: Some("c1".into()),
                        storage_key: Some("k1".into()),
                        revision: 1,
                    }],
                    updated_report: None,
                    reasons: Vec::new(),
                },
            )
            .unwrap();

            let discard =
                tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
                    .await
                    .expect("commit_discard dispatched")
                    .unwrap();
            assert_eq!(
                discard.action,
                close_preflight::FinalizeAction::CommitDiscard
            );
            let op_id = discard.operation_id.clone();

            // Deliver commit_discard DiscardedOk reply; run_mobile_commit_prepare
            // returns Ready(prepared), leaving the caller in the exact gap
            // BEFORE stage_pending_navigation_core runs.
            close_preflight::close_preflight_finalized_impl(
                &state,
                close_preflight::ClosePreflightFinalized {
                    operation_id: op_id.clone(),
                    request_id: discard.request_id,
                    document_id: "doc-gap".into(),
                    status: close_preflight::FinalizeStatus::DiscardedOk,
                    short_lease_disarmed: true,
                    verified_targets: vec![close_preflight::VerifiedTarget {
                        tab_id: "t1".into(),
                        tab_lifetime_id: "lt1".into(),
                        local_edit_revision: 1,
                        copy_id: Some("c1".into()),
                        storage_key: Some("k1".into()),
                        revision: 1,
                    }],
                    updated_report: None,
                    reasons: Vec::new(),
                },
            )
            .unwrap();
            let prepared =
                match tokio::time::timeout(std::time::Duration::from_secs(2), prepare_task)
                    .await
                    .expect("prepare returned Ready")
                    .unwrap()
                {
                    close_preflight::MobileCommitPrepareOutcome::Ready(p) => p,
                    other => panic!("expected Ready(prepared), got {other:?}"),
                };
            assert!(
                prepared.backstop_commit_deadline
                    >= close_preflight::backstop_commit_deadline_from(before_discard),
                "nonempty discard backstop started before the disarming send"
            );
            assert_eq!(prepared.operation_id, op_id);

            // Forced Home overtakes in the finalize-to-staging gap before the
            // old switch calls navigate_main_on_ui_thread.
            state.set_defer_mock_commit_for_test(true);
            *state.uncommitted_bound_for_test.lock().unwrap() =
                Some(std::time::Duration::from_secs(5));
            let forced_outcome = mobile_auth::mobile_back_to_computers_impl(
                app.handle(),
                &main,
                &state,
                Some("window_hidden".into()),
                Some("w-gap".into()),
            )
            .await
            .unwrap();
            assert_eq!(
                forced_outcome,
                close_preflight::MobileLeaveOutcome::Navigated
            );

            let home_dispatch_id = {
                let nav = state.navigation_lock.lock().unwrap();
                let pending = nav.pending.as_ref().expect("forced Home is pending");
                assert!(
                    pending
                        .recovery_ops
                        .iter()
                        .any(|op| op.operation_id == op_id),
                    "forced Home must adopt finalized op_id from finalize-to-staging handoff"
                );
                pending.dispatch_id
            };

            // The old switch now reaches navigate_main_on_ui_thread with its
            // stale Exact(ticket_a) claim: it must fail with superseded and
            // MUST NOT spuriously dispatch resume_and_restore while Home loads.
            let stale_err = navigate_main_on_ui_thread(
                app.handle(),
                &main,
                &state,
                remote_b,
                state::NavigationClaim::Exact(ticket_a),
                state::StagedNavigationMeta {
                    prepared_commit: Some(prepared),
                    ..Default::default()
                },
            )
            .expect_err("superseded switch must fail Exact claim");
            assert!(stale_err.contains("superseded"), "{stale_err}");
            assert!(
                finalize_rx.try_recv().is_err(),
                "superseded switch must not restore A while forced Home owns op_id"
            );

            if home_fails_provisionally {
                // Provisional failure of forced Home restores A via adopted op_id.
                assert!(fail_pending_navigation(
                    app.handle(),
                    &state,
                    home_dispatch_id
                ));
                let restore =
                    tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
                        .await
                        .expect("failed forced Home must restore adopted op_id")
                        .unwrap();
                assert_eq!(
                    restore.action,
                    close_preflight::FinalizeAction::ResumeAndRestore
                );
                assert_eq!(restore.operation_id, op_id);
                assert_eq!(state.committed_url(), Some(remote_a));
            } else {
                // Successful commit of forced Home leaves A un-restored and lands on Home.
                let dispatched_home = main.url().unwrap();
                assert!(commit_navigation(
                    app.handle(),
                    &state,
                    &dispatched_home,
                    None
                ));
                assert!(same_page(&state.committed_url().unwrap(), &home));
                assert!(
                    finalize_rx.try_recv().is_err(),
                    "committed forced Home must send zero resume_and_restore events for A"
                );
            }
        }
    }

    #[tokio::test]
    async fn android_retrying_error_retires_seq_and_identical_marker_retry_with_zero_delete() {
        use std::sync::atomic::AtomicUsize;

        let delete_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits_r = Arc::clone(&delete_hits);
        let router = axum::Router::new().route(
            "/api/library/windows/{wid}",
            axum::routing::delete(move || {
                let hits = Arc::clone(&delete_hits_r);
                async move {
                    hits.fetch_add(1, Ordering::AcqRel);
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let origin_a = format!("http://{addr}");

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        state.devservers.set(
            "dev-retry-err".into(),
            devserver::direct_conn(&origin_a, "tok-a").unwrap(),
        );
        state.devserver_feed.register_windows(
            "dev-retry-err".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                sample_remote_record("lib-re", "w-re", chan_server::WindowKind::Workspace),
            ]))),
        );
        let remote_a: url::Url = format!("{origin_a}/notes?w=w-re&lib=lib-re&t=tok-a")
            .parse()
            .unwrap();
        let remote_a_stripped: url::Url = format!("{origin_a}/notes?w=w-re&lib=lib-re")
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_a.as_str());
        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_bound_for_test.lock().unwrap() = Some(std::time::Duration::from_secs(5));

        on_android_page_started(app.handle(), 1, remote_a.as_str());
        on_android_commit_visible(app.handle(), 1, remote_a_stripped.as_str());
        let gen_a = state.committed_gen();
        close_preflight::close_preflight_register_impl(&state, "doc-re".into(), 1, true, None)
            .unwrap();

        let mut preflight_rx = state.close_preflight.tap_preflight_events();
        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let state_r = Arc::clone(&state);
        let responder = tokio::spawn(async move {
            let ev = preflight_rx.recv().await.unwrap();
            close_preflight::close_preflight_ack_impl(&state_r, &ev.request_id, "doc-re").unwrap();
            close_preflight::close_preflight_report_impl(
                &state_r,
                clean_preflight_report(&ev.request_id, "doc-re", "clean", 1),
            )
            .unwrap();
            let freeze = finalize_rx.recv().await.unwrap();
            close_preflight::close_preflight_finalized_impl(
                &state_r,
                close_preflight::ClosePreflightFinalized {
                    operation_id: freeze.operation_id.clone(),
                    request_id: freeze.request_id,
                    document_id: "doc-re".into(),
                    status: close_preflight::FinalizeStatus::FrozenOk,
                    short_lease_disarmed: true,
                    verified_targets: Vec::new(),
                    updated_report: None,
                    reasons: Vec::new(),
                },
            )
            .unwrap();
            let cp = finalize_rx.recv().await.unwrap();
            assert_eq!(cp.action, close_preflight::FinalizeAction::CommitPoint);
            (finalize_rx, freeze.operation_id)
        });

        let dispatch_wait = state.pending_dispatch_notify.notified();
        let main_c = main.clone();
        let state_c = Arc::clone(&state);
        let close_task =
            tokio::spawn(async move { request_close_window_impl(&main_c, &state_c).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), dispatch_wait)
            .await
            .expect("close staged Computers departure");
        let (mut finalize_rx, op_id) = responder.await.unwrap();

        let computers_url = main.url().unwrap();
        on_android_page_started(app.handle(), 2, computers_url.as_str());

        // Retrying ERROR_CONNECT immediately retires seq 2 and its dispatch
        // marker while keeping pending ownership intact.
        on_android_main_frame_error(app.handle(), 2, Some(computers_url.as_str()), -6, true);
        assert!(state.has_pending_navigation());
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);

        // Synthetic finish and commit for failed seq 2 must never authorize DELETE.
        on_android_page_finished(app.handle(), 2, computers_url.as_str());
        on_android_commit_visible(app.handle(), 2, computers_url.as_str());
        assert!(state.has_pending_navigation());
        assert_eq!(state.committed_gen(), gen_a);
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);

        // An identical-marker retry at seq 3 also fails closed with zero DELETE.
        on_android_page_started(app.handle(), 3, computers_url.as_str());
        on_android_commit_visible(app.handle(), 3, computers_url.as_str());
        on_android_page_finished(app.handle(), 3, computers_url.as_str());
        assert!(state.has_pending_navigation());
        assert_eq!(state.committed_gen(), gen_a);
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);

        // Terminal error cleans up pending and restores the outgoing page with zero DELETE.
        on_android_main_frame_error(app.handle(), 3, Some(computers_url.as_str()), -6, false);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), close_task)
            .await
            .expect("close finishes after terminal error")
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome,
            close_preflight::MobileLeaveOutcome::stayed("departure_failed")
        );
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);
        let restore = tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
            .await
            .expect("terminal error dispatches resume_and_restore")
            .unwrap();
        assert_eq!(
            restore.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        assert_eq!(restore.operation_id, op_id);

        server.abort();
    }

    #[tokio::test]
    async fn android_unrelated_url_error_does_not_fail_or_taint_active_departure() {
        use std::sync::atomic::AtomicUsize;

        let delete_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits_r = Arc::clone(&delete_hits);
        let router = axum::Router::new().route(
            "/api/library/windows/{wid}",
            axum::routing::delete(move || {
                let hits = Arc::clone(&delete_hits_r);
                async move {
                    hits.fetch_add(1, Ordering::AcqRel);
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let origin_a = format!("http://{addr}");

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        state.devservers.set(
            "dev-unrel".into(),
            devserver::direct_conn(&origin_a, "tok-a").unwrap(),
        );
        state.devserver_feed.register_windows(
            "dev-unrel".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                sample_remote_record("lib-un", "w-un", chan_server::WindowKind::Workspace),
            ]))),
        );
        let remote_a: url::Url = format!("{origin_a}/notes?w=w-un&lib=lib-un")
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_a.as_str());
        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_bound_for_test.lock().unwrap() = Some(std::time::Duration::from_secs(5));

        on_android_page_started(app.handle(), 1, remote_a.as_str());
        on_android_commit_visible(app.handle(), 1, remote_a.as_str());
        close_preflight::record_native_vocabulary(&state, None);

        let dispatch_wait = state.pending_dispatch_notify.notified();
        let main_c = main.clone();
        let state_c = Arc::clone(&state);
        let close_task =
            tokio::spawn(async move { request_close_window_impl(&main_c, &state_c).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), dispatch_wait)
            .await
            .expect("close staged Computers departure");

        let computers_url = main.url().unwrap();
        on_android_page_started(app.handle(), 2, computers_url.as_str());

        // An unrelated URL error carrying the live load_seq must be rejected
        // without failing pending or poisoning seq 2.
        on_android_main_frame_error(
            app.handle(),
            2,
            Some("https://unrelated.example/fail"),
            -8,
            false,
        );
        assert!(state.has_pending_navigation());
        assert_eq!(
            state
                .navigation_lock
                .lock()
                .unwrap()
                .android_active_load
                .as_ref()
                .map(|a| a.load_seq),
            Some(2)
        );
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);

        on_android_commit_visible(app.handle(), 2, computers_url.as_str());
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), close_task)
            .await
            .expect("close completes after valid commit visible")
            .unwrap()
            .unwrap();
        assert_eq!(outcome, close_preflight::MobileLeaveOutcome::Navigated);
        assert_eq!(delete_hits.load(Ordering::Acquire), 1);

        server.abort();
    }

    #[tokio::test]
    async fn stale_foreground_resume_ticket_preserves_active_non_parking_reload_across_retry_failures(
    ) {
        let (dir, state) = test_state();
        let embedded = embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let fabric = wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        state.listeners_proved.store(true, Ordering::Release);
        fabric.set_proxy_loopback_allowed(true);

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let origin = "https://reload-stale-fg.example";
        let remote_url: url::Url = format!("{origin}/notes?w=w-sfg").parse().unwrap();
        state.devservers.set(
            "dev-sfg".into(),
            devserver::direct_conn(origin, "tok").unwrap(),
        );
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url.clone()));
        state.set_committed_last_remote_origin(Some((origin.into(), "dev-sfg".into())));
        close_preflight::close_preflight_register_impl(&state, "doc-sfg".into(), 1, true, None)
            .unwrap();

        // Capture a stale resume ticket before suspend, then complete a fresh
        // suspend -> foreground resume cycle into the new epoch.
        let stale_ticket = mobile_auth::foreground_resume_ticket(app.handle()).unwrap();
        mobile_auth::suspend_mobile(app.handle()).unwrap();
        let fresh_ticket = mobile_auth::foreground_resume_ticket(app.handle()).unwrap();
        fabric.queue_proxy_probe_for_test(Ok(true));
        assert_eq!(
            mobile_auth::complete_mobile_foreground_resume(app.handle(), fresh_ticket)
                .await
                .unwrap(),
            mobile_auth::ResumeOutcome::Complete
        );
        // Also capture a same-epoch ticket taken BEFORE the reload starts.
        let pre_reload_same_epoch_ticket =
            mobile_auth::foreground_resume_ticket(app.handle()).unwrap();

        fabric.queue_proxy_probe_for_test(Err(std::io::ErrorKind::WouldBlock));
        fabric.queue_proxy_probe_for_test(Err(std::io::ErrorKind::WouldBlock));

        let park_dispatches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let count = Arc::clone(&park_dispatches);
            *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
                count.fetch_add(1, Ordering::AcqRel);
                job();
                Ok(())
            }));
        }

        let mut preflight_rx = state.close_preflight.tap_preflight_events();
        let (tap_tx, mut tap_rx) = tokio::sync::mpsc::unbounded_channel();
        *state.recovery_event_tap.lock().unwrap() = Some(tap_tx);
        let state_responder = Arc::clone(&state);
        let responder = tokio::spawn(async move {
            let ev = preflight_rx.recv().await.unwrap();
            assert_eq!(ev.action, close_preflight::ClosePreflightAction::Reload);
            close_preflight::close_preflight_ack_impl(&state_responder, &ev.request_id, "doc-sfg")
                .unwrap();
            close_preflight::close_preflight_report_impl(
                &state_responder,
                clean_preflight_report(&ev.request_id, "doc-sfg", "clean", 1),
            )
            .unwrap();
        });

        let err = reload_window_impl(&main, &state)
            .await
            .expect_err("initial broken proxy probe must return Err");
        responder.await.unwrap();
        assert!(err.contains("proxy listener identity is unknown"), "{err}");
        assert!(state.is_non_parking_reload_active());

        // Deliver the stale pre-suspend ticket immediately after the first
        // failed reload probe: it must return Superseded and keep protection armed.
        assert_eq!(
            mobile_auth::complete_mobile_foreground_resume(app.handle(), stale_ticket)
                .await
                .unwrap(),
            mobile_auth::ResumeOutcome::Superseded
        );
        assert!(
            state.is_non_parking_reload_active(),
            "superseded foreground resume must preserve active non-parking reload guard"
        );

        let first_retry = tokio::time::timeout(std::time::Duration::from_secs(2), tap_rx.recv())
            .await
            .expect("initial Retrying event emitted")
            .unwrap();
        assert_eq!(first_retry["phase"], "retrying");

        let second_retry = tokio::time::timeout(std::time::Duration::from_secs(3), tap_rx.recv())
            .await
            .expect("retry_listeners second failure must emit Retrying")
            .unwrap();
        assert_eq!(second_retry["phase"], "retrying");

        // After the second WouldBlock, the live editor must remain mounted with
        // zero park UI dispatches.
        assert_eq!(main.url().unwrap(), remote_url);
        assert_ne!(main.url().unwrap(), computers_unavailable_url());
        assert_eq!(state.committed_url(), Some(remote_url.clone()));
        assert!(!state.is_computers_error_page());
        assert!(state.is_non_parking_reload_active());
        assert_eq!(
            park_dispatches.load(Ordering::Acquire),
            0,
            "stale foreground resume must never allow retry failure to park the live editor"
        );

        // Even a pre-reload ticket captured in the same epoch must preserve the
        // newer reload's non-parking guard if the probe fails.
        fabric.queue_proxy_probe_for_test(Err(std::io::ErrorKind::WouldBlock));
        let same_epoch_outcome = mobile_auth::complete_mobile_foreground_resume(
            app.handle(),
            pre_reload_same_epoch_ticket,
        )
        .await
        .unwrap();
        assert!(matches!(
            same_epoch_outcome,
            mobile_auth::ResumeOutcome::RecoveryFailed(_)
        ));
        assert_eq!(main.url().unwrap(), remote_url);
        assert!(state.is_non_parking_reload_active());
        assert_eq!(park_dispatches.load(Ordering::Acquire), 0);

        *state.main_thread_dispatch_hook.lock().unwrap() = None;
        state.cancel_listener_recovery();
    }

    #[tokio::test]
    async fn wireguard_full_retirement_retains_committed_binding_on_reload_rollback_and_spares_successor(
    ) {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let origin = "https://wg-rollback.example";
        let page: url::Url = format!("{origin}/notes?w=w-rb").parse().unwrap();
        let id = "gw:aabbccdd:alice:dev-rb";
        let main = runtime_capability::tests::window_at(&app, "main", page.as_str());

        let setup_reload_and_queue_stop =
            |state: &Arc<AppState>, main: &tauri::WebviewWindow<_>| {
                state
                    .devservers
                    .set(id.into(), devserver::direct_conn(origin, "tok").unwrap());
                main.navigate(page.clone()).unwrap();
                let policy_gen = state.native_policy_generation(id);
                state.set_defer_mock_commit_for_test(false);
                close_preflight::stage_pending_navigation_core(
                    state,
                    page.clone(),
                    state::NavigationClaim::Force,
                    state::StagedNavigationMeta {
                        target_selected_wireguard: Some(state::StagedWireguardSelection {
                            id: id.into(),
                            origin: origin.into(),
                            generation: policy_gen,
                        }),
                        target_last_remote_origin: Some((origin.into(), id.into())),
                        ..Default::default()
                    },
                )
                .unwrap();
                let init = close_preflight::apply_commit_navigation_core(state, &page, None);
                assert!(init.committed && !init.off_list);

                state.set_defer_mock_commit_for_test(true);
                *state.uncommitted_bound_for_test.lock().unwrap() =
                    Some(std::time::Duration::from_secs(5));
                let reload_dispatch = navigate_main_on_ui_thread(
                    app.handle(),
                    main,
                    state,
                    page.clone(),
                    state::NavigationClaim::Force,
                    staged_meta_for_remote_reload(state, &page, None),
                )
                .unwrap();

                type QueuedJob = Box<dyn FnOnce() + Send + 'static>;
                let queued_stop: Arc<Mutex<Option<QueuedJob>>> = Arc::new(Mutex::new(None));
                {
                    let slot = Arc::clone(&queued_stop);
                    *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
                        *slot.lock().unwrap() = Some(job);
                        Ok(())
                    }));
                }
                state.devservers.remove(id);
                state.bump_native_policy_generation(id);
                wireguard::stop_selected(app.handle(), state, id);
                *state.main_thread_dispatch_hook.lock().unwrap() = None;
                let stop_job = queued_stop
                    .lock()
                    .unwrap()
                    .take()
                    .expect("stop_selected queued UI turn");
                (reload_dispatch, stop_job)
            };

        // Part A: failing the pending same-origin reload before queued stop runs
        // must still recognize the surviving committed binding and send main home.
        let (reload_dispatch, stop_job) = setup_reload_and_queue_stop(&state, &main);
        assert!(fail_pending_navigation(
            app.handle(),
            &state,
            reload_dispatch
        ));
        assert!(!state.has_pending_navigation());
        assert_eq!(state.committed_url(), Some(page.clone()));
        fake.calls.lock().unwrap().clear();
        state.set_defer_mock_commit_for_test(false);
        stop_job();
        assert!(
            fake.calls.lock().unwrap().iter().any(|c| c == "stop:main"),
            "queued stop must still stop the surviving retired committed page"
        );
        assert!(
            same_page(&main.url().unwrap(), &home),
            "main must leave the retired page after reload rollback + queued stop"
        );
        assert!(same_page(&state.committed_url().unwrap(), &home));

        // Part B: a genuine pending successor staged before queued stop runs must be spared.
        let succ_origin = "https://wg-successor.example";
        let succ_url: url::Url = format!("{succ_origin}/notes?w=w-succ").parse().unwrap();
        state.devservers.set(
            "dev-succ".into(),
            devserver::direct_conn(succ_origin, "tok-s").unwrap(),
        );
        let (reload_dispatch_b, stop_job_b) = setup_reload_and_queue_stop(&state, &main);
        assert!(fail_pending_navigation(
            app.handle(),
            &state,
            reload_dispatch_b
        ));
        let succ_dispatch = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            succ_url.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_last_remote_origin: Some((succ_origin.into(), "dev-succ".into())),
                ..Default::default()
            },
        )
        .unwrap();
        fake.calls.lock().unwrap().clear();
        stop_job_b();
        assert!(
            !fake.calls.lock().unwrap().iter().any(|c| c == "stop:main"),
            "queued stop must spare a genuine pending successor"
        );
        assert_eq!(
            state
                .navigation_lock
                .lock()
                .unwrap()
                .pending
                .as_ref()
                .map(|p| p.dispatch_id),
            Some(succ_dispatch)
        );
        assert!(commit_navigation(app.handle(), &state, &succ_url, None));
        assert_eq!(state.committed_url(), Some(succ_url.clone()));

        // Part C: a genuine committed successor must also be spared.
        let (_reload_dispatch_c, stop_job_c) = setup_reload_and_queue_stop(&state, &main);
        state.set_defer_mock_commit_for_test(false);
        let _ = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            succ_url.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_last_remote_origin: Some((succ_origin.into(), "dev-succ".into())),
                ..Default::default()
            },
        )
        .unwrap();
        fake.calls.lock().unwrap().clear();
        stop_job_c();
        assert!(
            !fake.calls.lock().unwrap().iter().any(|c| c == "stop:main"),
            "queued stop must spare a genuine committed successor"
        );
        assert_eq!(main.url().unwrap(), succ_url);
        assert_eq!(state.committed_url(), Some(succ_url));
    }

    #[tokio::test]
    async fn revoked_pending_reload_is_still_rejected_when_connection_reintroduced_at_same_origin()
    {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let origin = "https://revoked-reintro.example";
        let page: url::Url = format!("{origin}/notes?w=w-ri").parse().unwrap();
        let id = "gw:aabbccdd:alice:dev-ri";
        state
            .devservers
            .set(id.into(), devserver::direct_conn(origin, "tok-1").unwrap());
        let main = runtime_capability::tests::window_at(&app, "main", page.as_str());
        let policy_gen = state.native_policy_generation(id);

        close_preflight::stage_pending_navigation_core(
            &state,
            page.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_selected_wireguard: Some(state::StagedWireguardSelection {
                    id: id.into(),
                    origin: origin.into(),
                    generation: policy_gen,
                }),
                target_last_remote_origin: Some((origin.into(), id.into())),
                ..Default::default()
            },
        )
        .unwrap();
        let init = close_preflight::apply_commit_navigation_core(&state, &page, None);
        assert!(init.committed && !init.off_list);

        state.set_defer_mock_commit_for_test(true);
        let _reload_dispatch = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            page.clone(),
            state::NavigationClaim::Force,
            staged_meta_for_remote_reload(&state, &page, None),
        )
        .unwrap();

        // Hold stop_selected while full retirement runs.
        type QueuedJob = Box<dyn FnOnce() + Send + 'static>;
        let queued_stop: Arc<Mutex<Option<QueuedJob>>> = Arc::new(Mutex::new(None));
        {
            let slot = Arc::clone(&queued_stop);
            *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
                *slot.lock().unwrap() = Some(job);
                Ok(())
            }));
        }
        state.devservers.remove(id);
        state.bump_native_policy_generation(id);
        wireguard::stop_selected(app.handle(), &state, id);
        *state.main_thread_dispatch_hook.lock().unwrap() = None;

        // Reintroduce a live connection at the exact same origin BEFORE the
        // revoked reload commits: matching revocation must dominate filter_allowed.
        state
            .devservers
            .set(id.into(), devserver::direct_conn(origin, "tok-2").unwrap());
        state.set_defer_mock_commit_for_test(false);
        assert!(commit_navigation(app.handle(), &state, &page, None));
        assert!(
            same_page(&main.url().unwrap(), &home),
            "reintroducing a connection at the same origin must not let a revoked reload commit"
        );
        assert!(same_page(&state.committed_url().unwrap(), &home));

        // Control: a fresh navigation staged under the new policy generation commits cleanly.
        let fresh_gen = state.native_policy_generation(id);
        close_preflight::stage_pending_navigation_core(
            &state,
            page.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_selected_wireguard: Some(state::StagedWireguardSelection {
                    id: id.into(),
                    origin: origin.into(),
                    generation: fresh_gen,
                }),
                target_last_remote_origin: Some((origin.into(), id.into())),
                ..Default::default()
            },
        )
        .unwrap();
        let fresh = close_preflight::apply_commit_navigation_core(&state, &page, None);
        assert!(fresh.committed && !fresh.off_list);
        assert_eq!(state.committed_url(), Some(page));
    }

    #[tokio::test]
    async fn pending_only_direct_retirement_stop_failure_retains_pending_ownership_until_terminal_error(
    ) {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        fake.fail_stop.store(true, Ordering::Release);
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let origin_cur = "https://direct-keep.example";
        let origin_old = "https://direct-stop-fail.example";
        let conn_cur = devserver::direct_conn(origin_cur, "tok-cur").unwrap();
        let conn_old = devserver::direct_conn(origin_old, "tok-old").unwrap();
        state.devservers.set("dev-cur".into(), conn_cur);
        state.devservers.set("dev-old".into(), conn_old.clone());

        let url_cur: url::Url = format!("{origin_cur}/notes?w=w-cur").parse().unwrap();
        let url_old: url::Url = format!("{origin_old}/notes?w=w-old").parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", url_cur.as_str());
        state.set_committed_url_for_test(Some(url_cur));
        state.set_committed_last_remote_origin(Some((origin_cur.into(), "dev-cur".into())));
        close_preflight::close_preflight_register_impl(&state, "doc-cur".into(), 1, true, None)
            .unwrap();
        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_bound_for_test.lock().unwrap() = Some(std::time::Duration::from_secs(5));

        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let prep = prepared_commit_for_test(&state, "op-retire-failstop", "doc-cur", true);
        let n1 = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            url_old.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_last_remote_origin: Some((origin_old.into(), "dev-old".into())),
                prepared_commit: Some(prep),
                ..Default::default()
            },
        )
        .unwrap();
        let cp = finalize_rx.recv().await.unwrap();
        assert_eq!(cp.action, close_preflight::FinalizeAction::CommitPoint);
        on_android_page_started(app.handle(), 2, url_old.as_str());

        // Retire dev-old with no successor while stop_webview_loading fails.
        state.devservers.remove("dev-old");
        navigation::leave_retired_connection(app.handle(), &state, "dev-old", Some(&conn_old));

        assert!(fake.calls.lock().unwrap().iter().any(|c| c == "stop:main"));
        assert!(
            state.has_pending_navigation(),
            "failed stop on pending-only direct retirement must retain pending ownership"
        );
        {
            let nav = state.navigation_lock.lock().unwrap();
            let pending = nav.pending.as_ref().expect("pending retained");
            assert_eq!(pending.dispatch_id, n1);
            assert!(pending.target_revoked);
            assert!(pending
                .recovery_ops
                .iter()
                .any(|op| op.operation_id == "op-retire-failstop"));
        }
        assert!(
            finalize_rx.try_recv().is_err(),
            "must not dispatch resume_and_restore before stop or terminal failure"
        );

        // Terminal load error finally proves the unstopped load failed and restores cleanly.
        on_android_main_frame_error(app.handle(), 2, Some(url_old.as_str()), -6, false);
        assert!(!state.has_pending_navigation());
        let restore = tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
            .await
            .expect("terminal error restores retained recovery op")
            .unwrap();
        assert_eq!(
            restore.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        assert_eq!(restore.operation_id, "op-retire-failstop");
    }

    #[tokio::test]
    async fn mobile_departure_timeout_refuses_caller_immediately_even_when_ui_stop_post_is_delayed()
    {
        use std::sync::atomic::AtomicUsize;

        let delete_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits_r = Arc::clone(&delete_hits);
        let router = axum::Router::new().route(
            "/api/library/windows/{wid}",
            axum::routing::delete(move || {
                let hits = Arc::clone(&delete_hits_r);
                async move {
                    hits.fetch_add(1, Ordering::AcqRel);
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let origin = format!("http://{addr}");

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        state.devservers.set(
            "dev-delayed-ui".into(),
            devserver::direct_conn(&origin, "tok").unwrap(),
        );
        state.devserver_feed.register_windows(
            "dev-delayed-ui".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                sample_remote_record("lib-dui", "w-dui", chan_server::WindowKind::Workspace),
            ]))),
        );
        let remote_url: url::Url = format!("{origin}/notes?w=w-dui&lib=lib-dui")
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url));
        close_preflight::close_preflight_register_impl(&state, "doc-dui".into(), 1, true, None)
            .unwrap();

        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_bound_for_test.lock().unwrap() =
            Some(std::time::Duration::from_millis(80));

        let mut preflight_rx = state.close_preflight.tap_preflight_events();
        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let state_r = Arc::clone(&state);
        let responder = tokio::spawn(async move {
            let ev = preflight_rx.recv().await.unwrap();
            close_preflight::close_preflight_ack_impl(&state_r, &ev.request_id, "doc-dui").unwrap();
            close_preflight::close_preflight_report_impl(
                &state_r,
                clean_preflight_report(&ev.request_id, "doc-dui", "clean", 1),
            )
            .unwrap();
            let freeze = finalize_rx.recv().await.unwrap();
            close_preflight::close_preflight_finalized_impl(
                &state_r,
                close_preflight::ClosePreflightFinalized {
                    operation_id: freeze.operation_id.clone(),
                    request_id: freeze.request_id,
                    document_id: "doc-dui".into(),
                    status: close_preflight::FinalizeStatus::FrozenOk,
                    short_lease_disarmed: true,
                    verified_targets: Vec::new(),
                    updated_report: None,
                    reasons: Vec::new(),
                },
            )
            .unwrap();
            let cp = finalize_rx.recv().await.unwrap();
            assert_eq!(cp.action, close_preflight::FinalizeAction::CommitPoint);
            (finalize_rx, freeze.operation_id)
        });

        let dispatch_wait = state.pending_dispatch_notify.notified();
        let main_c = main.clone();
        let state_c = Arc::clone(&state);
        let close_task =
            tokio::spawn(async move { request_close_window_impl(&main_c, &state_c).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), dispatch_wait)
            .await
            .expect("close staged Computers departure");
        let (mut finalize_rx, op_id) = responder.await.unwrap();

        let computers_url = main.url().unwrap();
        on_android_page_started(app.handle(), 2, computers_url.as_str());

        // Accept the UI stop post (Ok(())) but hold its callback indefinitely
        // to simulate a blocked/delayed main thread.
        type QueuedJob = Box<dyn FnOnce() + Send + 'static>;
        let held_ui_job: Arc<Mutex<Option<QueuedJob>>> = Arc::new(Mutex::new(None));
        let job_posted = Arc::new(tokio::sync::Notify::new());
        {
            let slot = Arc::clone(&held_ui_job);
            let posted = Arc::clone(&job_posted);
            *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
                *slot.lock().unwrap() = Some(job);
                posted.notify_one();
                Ok(())
            }));
        }

        // Caller must receive departure_timeout immediately at expiry without
        // waiting for the delayed UI stop callback to execute.
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), close_task)
            .await
            .expect("close caller must not be stranded waiting on delayed UI callback")
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome,
            close_preflight::MobileLeaveOutcome::stayed("departure_timeout")
        );
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);
        assert!(
            state.has_pending_navigation(),
            "pending ownership stays retained until the delayed UI stop executes"
        );
        assert!(finalize_rx.try_recv().is_err());

        // Once the delayed UI callback runs, stop_webview_loading executes and
        // restores the surviving page cleanly.
        let maybe_job = held_ui_job.lock().unwrap().take();
        let job = match maybe_job {
            Some(job) => job,
            None => {
                tokio::time::timeout(std::time::Duration::from_secs(1), job_posted.notified())
                    .await
                    .expect("UI stop closure was posted");
                held_ui_job.lock().unwrap().take().expect("UI stop job")
            }
        };
        *state.main_thread_dispatch_hook.lock().unwrap() = None;
        job();
        assert!(!state.has_pending_navigation());
        let restore = tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
            .await
            .expect("delayed UI stop restores surviving page")
            .unwrap();
        assert_eq!(
            restore.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        assert_eq!(restore.operation_id, op_id);

        server.abort();
    }

    #[tokio::test]
    async fn mobile_departure_timeout_reconciles_terminal_error_delivered_during_failing_stop() {
        use std::sync::atomic::AtomicUsize;

        let delete_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits_r = Arc::clone(&delete_hits);
        let router = axum::Router::new().route(
            "/api/library/windows/{wid}",
            axum::routing::delete(move || {
                let hits = Arc::clone(&delete_hits_r);
                async move {
                    hits.fetch_add(1, Ordering::AcqRel);
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let origin = format!("http://{addr}");

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        state.devservers.set(
            "dev-err-instop".into(),
            devserver::direct_conn(&origin, "tok").unwrap(),
        );
        state.devserver_feed.register_windows(
            "dev-err-instop".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                sample_remote_record("lib-eis", "w-eis", chan_server::WindowKind::Workspace),
            ]))),
        );
        let remote_url: url::Url = format!("{origin}/notes?w=w-eis&lib=lib-eis")
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url));
        close_preflight::close_preflight_register_impl(&state, "doc-eis".into(), 1, true, None)
            .unwrap();

        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_bound_for_test.lock().unwrap() =
            Some(std::time::Duration::from_millis(80));

        let mut preflight_rx = state.close_preflight.tap_preflight_events();
        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let state_r = Arc::clone(&state);
        let responder = tokio::spawn(async move {
            let ev = preflight_rx.recv().await.unwrap();
            close_preflight::close_preflight_ack_impl(&state_r, &ev.request_id, "doc-eis").unwrap();
            close_preflight::close_preflight_report_impl(
                &state_r,
                clean_preflight_report(&ev.request_id, "doc-eis", "clean", 1),
            )
            .unwrap();
            let freeze = finalize_rx.recv().await.unwrap();
            close_preflight::close_preflight_finalized_impl(
                &state_r,
                close_preflight::ClosePreflightFinalized {
                    operation_id: freeze.operation_id.clone(),
                    request_id: freeze.request_id,
                    document_id: "doc-eis".into(),
                    status: close_preflight::FinalizeStatus::FrozenOk,
                    short_lease_disarmed: true,
                    verified_targets: Vec::new(),
                    updated_report: None,
                    reasons: Vec::new(),
                },
            )
            .unwrap();
            let cp = finalize_rx.recv().await.unwrap();
            assert_eq!(cp.action, close_preflight::FinalizeAction::CommitPoint);
            (finalize_rx, freeze.operation_id)
        });

        let dispatch_wait = state.pending_dispatch_notify.notified();
        let main_c = main.clone();
        let state_c = Arc::clone(&state);
        let close_task =
            tokio::spawn(async move { request_close_window_impl(&main_c, &state_c).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), dispatch_wait)
            .await
            .expect("close staged Computers departure");
        let (mut finalize_rx, op_id) = responder.await.unwrap();

        let computers_url = main.url().unwrap();
        on_android_page_started(app.handle(), 4, computers_url.as_str());

        // Deliver a terminal error for seq 4 synchronously INSIDE a failing
        // stop_webview_loading call.
        let app_in_stop = app.handle().clone();
        let url_in_stop = computers_url.clone();
        let stop_done = Arc::new(tokio::sync::Notify::new());
        let stop_done_hook = Arc::clone(&stop_done);
        *fake.on_stop_webview_loading.lock().unwrap() = Some(Arc::new(move |_label| {
            on_android_main_frame_error(&app_in_stop, 4, Some(url_in_stop.as_str()), -6, false);
            stop_done_hook.notify_one();
            Err("simulated stop failure".into())
        }));

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), close_task)
            .await
            .expect("close returns departure_timeout")
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome,
            close_preflight::MobileLeaveOutcome::stayed("departure_timeout")
        );
        assert_eq!(delete_hits.load(Ordering::Acquire), 0);

        // Wait for the UI stop attempt to finish and reconcile the terminal error.
        let restore = tokio::time::timeout(std::time::Duration::from_secs(2), finalize_rx.recv())
            .await
            .expect("terminal error inside failing stop must reconcile and dispatch restore")
            .unwrap();
        *fake.on_stop_webview_loading.lock().unwrap() = None;
        assert_eq!(
            restore.action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        assert_eq!(restore.operation_id, op_id);
        assert!(
            !state.has_pending_navigation(),
            "pending must be cleared once terminal error during failing stop reconciles"
        );

        server.abort();
    }

    #[tokio::test]
    async fn expire_pending_navigation_does_not_fence_unrelated_active_load_or_its_registrations() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let origin = "https://expire-unrelated.example";
        state.devservers.set(
            "dev-exp-u".into(),
            devserver::direct_conn(origin, "tok").unwrap(),
        );
        let initial_url: url::Url = format!("{origin}/notes?w=w-init").parse().unwrap();
        let other_url: url::Url = format!("{origin}/notes?w=w-other").parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", initial_url.as_str());
        state.set_committed_url_for_test(Some(initial_url));
        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_bound_for_test.lock().unwrap() = Some(std::time::Duration::from_secs(5));

        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let (dep_tx, dep_rx) = tokio::sync::oneshot::channel();
        let d_other = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            home,
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                departure_tx: Some(dep_tx),
                ..Default::default()
            },
        )
        .unwrap();
        let expired_computers_url = main.url().unwrap();

        // An unrelated active load (seq 6) starts and buffers a registration
        // while d_other stays in Dispatched.
        on_android_page_started(app.handle(), 6, other_url.as_str());
        close_preflight::close_preflight_register_impl(&state, "doc-other".into(), 1, true, None)
            .unwrap();

        // Run REAL expire_pending_navigation for d_other.
        close_preflight::expire_pending_navigation(app.handle(), Arc::clone(&state), d_other);
        assert!(!dep_rx.await.unwrap());
        assert!(
            !fake
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|call| call == "stop:main"),
            "expiry stopped the unrelated active WebView load"
        );
        assert!(!state.has_pending_navigation());
        assert_eq!(
            state
                .navigation_lock
                .lock()
                .unwrap()
                .android_active_load
                .as_ref()
                .map(|a| a.load_seq),
            Some(6),
            "expiring d_other must preserve the unrelated active load buffer"
        );

        // Unrelated active load seq 6 must NOT be fenced: visible and finished
        // must commit other_url, drain the buffer, and replay its registration.
        on_android_commit_visible(app.handle(), 6, other_url.as_str());
        on_android_page_finished(app.handle(), 6, other_url.as_str());
        assert_eq!(state.committed_url(), Some(other_url));
        assert!(
            state
                .navigation_lock
                .lock()
                .unwrap()
                .android_active_load
                .is_none(),
            "committing seq 6 must drain its buffered boot IPC"
        );
        assert_eq!(
            state.document_support_snapshot().1,
            close_preflight::DocumentSupport::Registered {
                document_id: "doc-other".into(),
                protocol_version: 1,
            },
            "buffered registration for unrelated active load seq 6 must replay on commit"
        );

        // Subsequent direct registration executes cleanly against committed state.
        close_preflight::close_preflight_register_impl(&state, "doc-other".into(), 1, true, None)
            .expect("direct registration succeeds after unrelated active load commits");

        // Stale callbacks for expired d_other's marked launcher URL remain fenced.
        let gen_other = state.committed_gen();
        on_android_page_started(app.handle(), 7, expired_computers_url.as_str());
        on_android_commit_visible(app.handle(), 7, expired_computers_url.as_str());
        assert_eq!(state.committed_gen(), gen_other);
    }

    enum Successor {
        Failed,
        Expired,
        ApprovedSameOrigin,
        OrganicSameOrigin,
        OrganicWhileDeferred,
    }

    async fn exercise_deferred_retirement(wireguard: bool, successor: Successor) {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let origin = "https://retired.example";
        let page: url::Url = format!("{origin}/notes?w=old").parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", page.as_str());
        state.set_committed_url_for_test(Some(page.clone()));
        state.set_committed_last_remote_origin(Some((origin.into(), "old".into())));
        let conn = devserver::direct_conn(origin, "old-token").unwrap();
        state.devservers.set("old".into(), conn.clone());
        let reload = wireguard.then(|| {
            wireguard::select_for_test(&state, "old", origin);
            state.set_defer_mock_commit_for_test(true);
            navigate_main_on_ui_thread(
                app.handle(),
                &main,
                &state,
                page.clone(),
                state::NavigationClaim::Force,
                staged_meta_for_remote_reload(&state, &page, None),
            )
            .unwrap()
        });

        let (queue, queued) = std::sync::mpsc::channel();
        *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
            queue.send(job).unwrap();
            Ok(())
        }));
        state.devservers.remove("old");
        if wireguard {
            state.bump_native_policy_generation("old");
            wireguard::stop_selected(app.handle(), &state, "old");
        } else {
            navigation::leave_retired_connection(app.handle(), &state, "old", Some(&conn));
        }
        *state.main_thread_dispatch_hook.lock().unwrap() = None;
        let retire = queued.try_recv().unwrap();
        if let Some(id) = reload {
            assert!(fail_pending_navigation(app.handle(), &state, id));
        }

        let same_origin = matches!(
            successor,
            Successor::ApprovedSameOrigin | Successor::OrganicSameOrigin
        );
        let next_origin = if same_origin {
            origin
        } else {
            "https://successor.example"
        };
        let next: url::Url = format!("{next_origin}/notes?w=new").parse().unwrap();
        state.devservers.set(
            "new".into(),
            devserver::direct_conn(next_origin, "new-token").unwrap(),
        );
        state.set_defer_mock_commit_for_test(!same_origin);
        if matches!(successor, Successor::OrganicSameOrigin) {
            main.navigate(next.clone()).unwrap();
            assert!(commit_navigation(app.handle(), &state, &next, None));
            retire();
            assert!(
                same_page(&state.committed_url().unwrap(), &home),
                "retirement spared an organic same-origin replacement"
            );
            return;
        }
        let id = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            next.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_last_remote_origin: Some((next_origin.into(), "new".into())),
                ..Default::default()
            },
        )
        .unwrap();
        state.set_defer_mock_commit_for_test(false);
        retire();
        assert!(!fake
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call == "stop:main"));
        if same_origin {
            assert_eq!(
                state.committed_url(),
                Some(next),
                "retirement evicted an approved same-origin successor"
            );
            return;
        }
        assert!(state.has_pending_navigation());
        assert_eq!(state.committed_url(), Some(page));
        if matches!(successor, Successor::OrganicWhileDeferred) {
            state.devservers.set("reintroduced".into(), conn);
            let organic: url::Url = format!("{origin}/notes?w=organic").parse().unwrap();
            main.navigate(organic.clone()).unwrap();
            assert!(commit_navigation(app.handle(), &state, &organic, None));
            assert!(
                same_page(&main.url().unwrap(), &home),
                "organic load canceled deferred eviction"
            );
            return;
        }
        if matches!(successor, Successor::Expired) {
            close_preflight::expire_pending_navigation(app.handle(), Arc::clone(&state), id);
        } else {
            assert!(fail_pending_navigation(app.handle(), &state, id));
        }
        assert!(
            same_page(&state.committed_url().unwrap(), &home),
            "retired page survived successor rollback"
        );
        assert!(same_page(&main.url().unwrap(), &home));
    }

    #[tokio::test]
    async fn wireguard_retirement_evicts_after_spared_successor_fails() {
        exercise_deferred_retirement(true, Successor::Failed).await;
    }

    #[tokio::test]
    async fn direct_retirement_evicts_after_spared_successor_expires() {
        exercise_deferred_retirement(false, Successor::Expired).await;
    }

    #[tokio::test]
    async fn direct_retirement_spares_only_approved_same_origin_successor() {
        exercise_deferred_retirement(false, Successor::OrganicSameOrigin).await;
        exercise_deferred_retirement(false, Successor::ApprovedSameOrigin).await;
    }

    #[tokio::test]
    async fn wireguard_retirement_spares_only_approved_same_origin_successor() {
        exercise_deferred_retirement(true, Successor::ApprovedSameOrigin).await;
        exercise_deferred_retirement(true, Successor::OrganicSameOrigin).await;
    }

    #[tokio::test]
    async fn direct_retirement_rejects_organic_reentry_while_eviction_is_deferred() {
        exercise_deferred_retirement(false, Successor::OrganicWhileDeferred).await;
    }

    #[tokio::test]
    async fn android_suspend_before_marked_start_still_releases_load_on_expiry() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let remote: url::Url = "https://suspend.example/notes".parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote.as_str());
        state.set_committed_url_for_test(Some(remote.clone()));
        state.set_defer_mock_commit_for_test(true);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let id = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            mobile_auth::mobile_launcher_url(&state).unwrap(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                departure_tx: Some(tx),
                ..Default::default()
            },
        )
        .unwrap();
        let marked = main.url().unwrap();
        assert!(marked.as_str().contains("chan_dispatch="));
        state.listeners_proved.store(false, Ordering::Release);
        on_android_page_started(app.handle(), 6, marked.as_str());
        close_preflight::expire_pending_navigation(app.handle(), Arc::clone(&state), id);
        assert!(!rx.await.unwrap());
        assert!(
            fake.calls
                .lock()
                .unwrap()
                .iter()
                .any(|call| call == "stop:main"),
            "suspend skipped stop for the marked Android load"
        );
        assert!(
            state
                .navigation_lock
                .lock()
                .unwrap()
                .android_active_load
                .is_none(),
            "suspend orphaned the marked Android load"
        );
        on_android_page_finished(app.handle(), 6, marked.as_str());
        assert_eq!(state.committed_url(), Some(remote));
        close_preflight::close_preflight_register_impl(&state, "outgoing".into(), 1, true, None)
            .unwrap();
        assert!(matches!(
            state.document_support_snapshot().1,
            close_preflight::DocumentSupport::Registered { .. }
        ));
    }

    async fn same_url_android_error(new_start: bool) {
        let (_dir, state) = test_state();
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let remote: url::Url = "https://same.example/notes?w=outgoing".parse().unwrap();
        let target: url::Url = "https://same.example/notes?w=next".parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote.as_str());
        state.set_committed_url_for_test(Some(remote));
        state.set_defer_mock_commit_for_test(true);
        let mut events = state.close_preflight.tap_finalize_events();
        on_android_page_started(app.handle(), 1, target.as_str());
        let id = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            target.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_last_remote_origin: Some(("https://same.example".into(), "dev".into())),
                prepared_commit: Some(prepared_commit_for_test(&state, "leave", "outgoing", true)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            events.try_recv().unwrap().action,
            close_preflight::FinalizeAction::CommitPoint
        );
        let seq = if new_start {
            on_android_page_started(app.handle(), 2, target.as_str());
            2
        } else {
            1
        };
        on_android_main_frame_error(app.handle(), seq, Some(target.as_str()), -2, false);
        assert!(
            state.has_pending_navigation(),
            "ambiguous error failed a same-URL successor"
        );
        assert!(events.try_recv().is_err());
        close_preflight::expire_pending_navigation(app.handle(), Arc::clone(&state), id);
        assert!(fake
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call == "stop:main"));
        assert_eq!(
            events.try_recv().unwrap().action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
    }

    #[tokio::test]
    async fn android_ambiguous_unmarked_error_waits_for_positive_stop() {
        same_url_android_error(true).await;
    }

    #[tokio::test]
    async fn android_old_error_cannot_fail_an_unstarted_same_url_successor() {
        same_url_android_error(false).await;
    }

    #[tokio::test]
    async fn ios_stalled_url_poll_does_not_delay_departure_timeout() {
        use std::time::Duration;
        let (_dir, state) = test_state();
        let _ = state
            .platform
            .set(Arc::new(platform::FakePlatform::default()));
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let page: url::Url = "https://stalled.example/notes".parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", page.as_str());
        state.set_committed_url_for_test(Some(page.clone()));
        *state.uncommitted_check_every_for_test.lock().unwrap() = Some(Duration::from_millis(5));
        state.set_uncommitted_bound_for_test(Some(Duration::from_millis(250)));
        let (entered, poll) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        *state.uncommitted_url_hook.lock().unwrap() = Some(Box::new(move || {
            let _ = entered.send(());
            let _ = blocked.recv_timeout(Duration::from_secs(5));
        }));
        let (tx, rx) = tokio::sync::oneshot::channel();
        navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            page,
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                departure_tx: Some(tx),
                ..Default::default()
            },
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), poll)
            .await
            .unwrap()
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), rx).await;
        release.send(()).unwrap();
        assert!(
            matches!(result, Ok(Ok(false))),
            "blocked URL read starved departure expiry"
        );
    }

    #[tokio::test]
    async fn android_pre_dispatch_stale_active_load_does_not_block_expiry_stop() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let origin = "https://pre-dispatch.example";
        let cur_url: url::Url = format!("{origin}/notes?w=cur").parse().unwrap();
        let stale_url: url::Url = format!("{origin}/notes?w=stale").parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", cur_url.as_str());
        state.set_committed_url_for_test(Some(cur_url));
        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_bound_for_test.lock().unwrap() = Some(std::time::Duration::from_secs(5));

        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        // An earlier unfinished load is already active before the next dispatch stages.
        on_android_page_started(app.handle(), 3, stale_url.as_str());
        assert_eq!(
            state
                .navigation_lock
                .lock()
                .unwrap()
                .android_active_load
                .as_ref()
                .map(|a| a.load_seq),
            Some(3)
        );

        let (tx, rx) = tokio::sync::oneshot::channel();
        let id = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            mobile_auth::mobile_launcher_url(&state).unwrap(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                departure_tx: Some(tx),
                prepared_commit: Some(prepared_commit_for_test(&state, "op-pre", "doc-cur", true)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            finalize_rx.try_recv().unwrap().action,
            close_preflight::FinalizeAction::CommitPoint
        );

        // The new dispatch expires before emitting its own onPageStarted.
        close_preflight::expire_pending_navigation(app.handle(), Arc::clone(&state), id);
        assert!(!rx.await.unwrap());
        assert!(
            fake.calls
                .lock()
                .unwrap()
                .iter()
                .any(|call| call == "stop:main"),
            "pre-dispatch stale active load skipped stop on expiry"
        );
        assert!(!state.has_pending_navigation());
        assert!(
            state
                .navigation_lock
                .lock()
                .unwrap()
                .android_active_load
                .is_none(),
            "pre-dispatch stale active load remained orphaned after stop"
        );
        assert_eq!(
            finalize_rx.try_recv().unwrap().action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
        close_preflight::close_preflight_register_impl(&state, "doc-cur".into(), 1, true, None)
            .unwrap();
        assert!(matches!(
            state.document_support_snapshot().1,
            close_preflight::DocumentSupport::Registered { .. }
        ));
    }

    #[tokio::test]
    async fn android_revoked_remote_pending_still_tracks_stops_and_fences_on_expiry() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        fake.fail_stop.store(true, Ordering::Release);
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let origin_cur = "https://keep-rev.example";
        let origin_old = "https://revoked-pending.example";
        let conn_cur = devserver::direct_conn(origin_cur, "tok-cur").unwrap();
        let conn_old = devserver::direct_conn(origin_old, "tok-old").unwrap();
        state.devservers.set("dev-cur".into(), conn_cur);
        state.devservers.set("dev-old".into(), conn_old.clone());

        let url_cur: url::Url = format!("{origin_cur}/notes?w=w-cur").parse().unwrap();
        let url_old: url::Url = format!("{origin_old}/notes?w=w-old&t=tok-old")
            .parse()
            .unwrap();
        let url_old_stripped: url::Url = format!("{origin_old}/notes?w=w-old").parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", url_cur.as_str());
        state.set_committed_url_for_test(Some(url_cur.clone()));
        state.set_committed_last_remote_origin(Some((origin_cur.into(), "dev-cur".into())));
        state.set_defer_mock_commit_for_test(true);
        *state.uncommitted_bound_for_test.lock().unwrap() = Some(std::time::Duration::from_secs(5));

        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let id = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            url_old.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_last_remote_origin: Some((origin_old.into(), "dev-old".into())),
                departure_tx: Some(tx),
                prepared_commit: Some(prepared_commit_for_test(
                    &state,
                    "op-rev-exp",
                    "doc-cur",
                    true,
                )),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            finalize_rx.try_recv().unwrap().action,
            close_preflight::FinalizeAction::CommitPoint
        );

        // Revoke the pending remote destination before its onPageStarted arrives;
        // stop fails so pending stays alive with target_revoked == true.
        state.devservers.remove("dev-old");
        navigation::leave_retired_connection(app.handle(), &state, "dev-old", Some(&conn_old));
        assert!(!rx.await.unwrap());
        assert!(state.has_pending_navigation());
        assert!(state
            .navigation_lock
            .lock()
            .unwrap()
            .pending
            .as_ref()
            .is_some_and(|pending| pending.target_revoked));

        fake.fail_stop.store(false, Ordering::Release);
        fake.calls.lock().unwrap().clear();

        // Start arrives after revocation, then expiry runs.
        on_android_page_started(app.handle(), 6, url_old_stripped.as_str());
        close_preflight::expire_pending_navigation(app.handle(), Arc::clone(&state), id);
        assert!(
            fake.calls
                .lock()
                .unwrap()
                .iter()
                .any(|call| call == "stop:main"),
            "revoked remote pending skipped stop on expiry"
        );
        assert!(!state.has_pending_navigation());
        assert!(
            state
                .navigation_lock
                .lock()
                .unwrap()
                .android_active_load
                .is_none(),
            "revoked remote pending orphaned its Android load on expiry"
        );
        assert_eq!(
            finalize_rx.try_recv().unwrap().action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );

        let gen_before = state.committed_gen();
        on_android_page_finished(app.handle(), 6, url_old_stripped.as_str());
        assert_eq!(state.committed_gen(), gen_before);
        assert_eq!(state.committed_url(), Some(url_cur));

        close_preflight::close_preflight_register_impl(&state, "doc-cur".into(), 1, true, None)
            .unwrap();
        assert!(matches!(
            state.document_support_snapshot().1,
            close_preflight::DocumentSupport::Registered { .. }
        ));

        // A revoked remote load whose start arrives after revocation also fails
        // cleanly on a main-frame error and restores its recovery op.
        let conn_old2 = devserver::direct_conn(origin_old, "tok-old2").unwrap();
        state.devservers.set("dev-old2".into(), conn_old2.clone());
        fake.fail_stop.store(true, Ordering::Release);
        let _id2 = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            url_old,
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                target_last_remote_origin: Some((origin_old.into(), "dev-old2".into())),
                prepared_commit: Some(prepared_commit_for_test(
                    &state,
                    "op-rev-err",
                    "doc-cur",
                    true,
                )),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            finalize_rx.try_recv().unwrap().action,
            close_preflight::FinalizeAction::CommitPoint
        );
        state.devservers.remove("dev-old2");
        navigation::leave_retired_connection(app.handle(), &state, "dev-old2", Some(&conn_old2));
        assert!(state.has_pending_navigation());

        on_android_page_started(app.handle(), 7, url_old_stripped.as_str());
        on_android_main_frame_error(app.handle(), 7, Some(url_old_stripped.as_str()), -6, false);
        assert!(!state.has_pending_navigation());
        assert!(state
            .navigation_lock
            .lock()
            .unwrap()
            .android_active_load
            .is_none());
        assert_eq!(
            finalize_rx.try_recv().unwrap().action,
            close_preflight::FinalizeAction::ResumeAndRestore
        );
    }

    #[tokio::test]
    async fn android_rotated_launcher_port_still_tracks_stops_and_fences_marked_load_on_expiry() {
        let (dir, state) = test_state();
        let embedded = embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        state.listeners_proved.store(true, Ordering::Release);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let remote: url::Url = "https://rotated-launcher.example/notes".parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote.as_str());
        state.set_committed_url_for_test(Some(remote.clone()));
        state.set_defer_mock_commit_for_test(true);

        let (tx, rx) = tokio::sync::oneshot::channel();
        let id = navigate_main_on_ui_thread(
            app.handle(),
            &main,
            &state,
            mobile_auth::mobile_launcher_url(&state).unwrap(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                departure_tx: Some(tx),
                ..Default::default()
            },
        )
        .unwrap();
        let marked = main.url().unwrap();
        let mut marked_stripped = marked.clone();
        {
            let kept: Vec<(String, String)> = marked
                .query_pairs()
                .filter(|(k, _)| k != "t")
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            let mut query = marked_stripped.query_pairs_mut();
            query.clear();
            for (k, v) in kept {
                query.append_pair(&k, &v);
            }
        }
        assert!(marked_stripped.as_str().contains("chan_dispatch="));

        // Suspend and rotate the loopback launcher to a fresh port, then restore proof on the new port.
        let old_port = state.embedded.get().unwrap().addr().port();
        state.listeners_proved.store(false, Ordering::Release);
        state
            .embedded
            .get()
            .unwrap()
            .restart_listener_on_fresh_port()
            .await
            .unwrap();
        assert_ne!(state.embedded.get().unwrap().addr().port(), old_port);
        state.listeners_proved.store(true, Ordering::Release);

        on_android_page_started(app.handle(), 6, marked_stripped.as_str());
        close_preflight::expire_pending_navigation(app.handle(), Arc::clone(&state), id);
        assert!(!rx.await.unwrap());
        assert!(
            fake.calls
                .lock()
                .unwrap()
                .iter()
                .any(|call| call == "stop:main"),
            "rotated launcher port skipped stop on expiry"
        );
        assert!(!state.has_pending_navigation());
        assert!(
            state
                .navigation_lock
                .lock()
                .unwrap()
                .android_active_load
                .is_none(),
            "rotated launcher port orphaned the marked Android load"
        );

        // Late finish for seq 6 and retries on a new seq carrying the same old-port
        // marker are both fenced without reopening android_active_load.
        on_android_page_finished(app.handle(), 6, marked_stripped.as_str());
        on_android_page_started(app.handle(), 7, marked_stripped.as_str());
        on_android_commit_visible(app.handle(), 7, marked_stripped.as_str());
        assert!(
            state
                .navigation_lock
                .lock()
                .unwrap()
                .android_active_load
                .is_none(),
            "rotated launcher port failed to fence the expired dispatch marker"
        );
        assert_eq!(state.committed_url(), Some(remote));

        close_preflight::close_preflight_register_impl(&state, "outgoing".into(), 1, true, None)
            .unwrap();
        assert!(matches!(
            state.document_support_snapshot().1,
            close_preflight::DocumentSupport::Registered { .. }
        ));
    }

    #[tokio::test]
    async fn mobile_freeze_wire_carries_report_request_id_and_others_omit_it() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let origin = "https://freeze-wire.example";
        state.devservers.set(
            "dev-freeze".into(),
            devserver::direct_conn(origin, "tok").unwrap(),
        );
        state.devserver_feed.register_windows(
            "dev-freeze".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                sample_remote_record("lib-freeze", "w-freeze", chan_server::WindowKind::Workspace),
            ]))),
        );
        let remote_url: url::Url = format!("{origin}/notes?w=w-freeze&lib=lib-freeze")
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url));
        close_preflight::close_preflight_register_impl(&state, "doc-freeze".into(), 1, true, None)
            .unwrap();

        let mut preflight_rx = state.close_preflight.tap_preflight_events();
        let mut finalize_rx = state.close_preflight.tap_finalize_events();
        let state_responder = Arc::clone(&state);
        let responder = tokio::spawn(async move {
            let ev1 = preflight_rx.recv().await.unwrap();
            close_preflight::close_preflight_ack_impl(
                &state_responder,
                &ev1.request_id,
                "doc-freeze",
            )
            .unwrap();
            close_preflight::close_preflight_report_impl(
                &state_responder,
                clean_preflight_report(&ev1.request_id, "doc-freeze", "clean", 1),
            )
            .unwrap();
            let fin = finalize_rx.recv().await.unwrap();
            close_preflight::close_preflight_finalized_impl(
                &state_responder,
                close_preflight::ClosePreflightFinalized {
                    operation_id: fin.operation_id.clone(),
                    request_id: fin.request_id.clone(),
                    document_id: "doc-freeze".into(),
                    status: close_preflight::FinalizeStatus::NewlyProtected,
                    short_lease_disarmed: false,
                    verified_targets: Vec::new(),
                    updated_report: None,
                    reasons: vec!["new-edit".into()],
                },
            )
            .unwrap();
            let resume = finalize_rx.recv().await.unwrap();
            let ev2 = preflight_rx.recv().await.unwrap();
            close_preflight::close_preflight_ack_impl(
                &state_responder,
                &ev2.request_id,
                "doc-freeze",
            )
            .unwrap();
            close_preflight::close_preflight_report_impl(
                &state_responder,
                clean_preflight_report(&ev2.request_id, "doc-freeze", "cancel", 2),
            )
            .unwrap();
            (ev1.request_id, fin, resume)
        });

        let outcome = request_close_window_impl(&main, &state).await.unwrap();
        let (report_req_id, fin, resume) = responder.await.unwrap();
        assert_eq!(
            outcome,
            close_preflight::MobileLeaveOutcome::stayed("user_cancelled")
        );
        assert_eq!(fin.action, close_preflight::FinalizeAction::FreezeAndVerify);
        let fin_wire = serde_json::to_value(&fin).unwrap();
        assert_eq!(
            fin_wire
                .get("reportRequestId")
                .and_then(serde_json::Value::as_str),
            Some(report_req_id.as_str()),
            "freeze_and_verify wire payload must carry reportRequestId"
        );
        assert_eq!(resume.action, close_preflight::FinalizeAction::Resume);
        assert!(
            serde_json::to_value(&resume)
                .unwrap()
                .get("reportRequestId")
                .is_none(),
            "resume wire payload must omit reportRequestId"
        );

        for detail in [
            close_preflight::ClosePreflightFinalizeDetail::commit_discard(
                "op-1".into(),
                "req-cd".into(),
                "doc-freeze".into(),
                1,
                Vec::new(),
            ),
            close_preflight::ClosePreflightFinalizeDetail::renew_lease(
                "op-1".into(),
                "req-rl".into(),
                "doc-freeze".into(),
            ),
            close_preflight::ClosePreflightFinalizeDetail::commit_point(
                "op-1".into(),
                "req-cp".into(),
                "doc-freeze".into(),
            ),
            close_preflight::ClosePreflightFinalizeDetail::resume_and_restore(
                "op-1".into(),
                "req-rr".into(),
                "doc-freeze".into(),
            ),
        ] {
            assert!(
                serde_json::to_value(&detail)
                    .unwrap()
                    .get("reportRequestId")
                    .is_none(),
                "{:?} wire payload must omit reportRequestId",
                detail.action
            );
        }
    }

    #[tokio::test]
    async fn web_content_termination_only_reloads_connected_remote_pages() {
        let (dir, state) = test_state();
        let server = embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(server).ok().unwrap();
        let fabric = wireguard::tests::fabric().await;
        state.gateway_manager.fabric.set(fabric).ok().unwrap();
        state.listeners_proved.store(true, Ordering::Release);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        let origin = "https://disconnected.example";
        let parked = format!("{origin}/notes?w=w-1").parse::<url::Url>().unwrap();
        let blank = "about:blank".parse::<url::Url>().unwrap();
        let mut targets = Vec::new();
        for current in [parked.clone(), blank] {
            state.set_committed_url_for_test(Some(current.clone()));
            if current == parked {
                state.set_committed_last_remote_origin(Some((origin.into(), "gone".into())));
                assert_eq!(
                    navigation::decide_main(&state, &current),
                    navigation::Decision::Refuse
                );
            }
            state.web_content_termination.lock().unwrap().pending_gen = Some(state.committed_gen());
            assert!(reload_terminated_main_after_resume(app.handle(), &state).await);
            targets.push(main.url().unwrap());
        }
        assert_eq!(targets, [home.clone(), home]);
    }

    #[tokio::test]
    async fn web_content_termination_waits_for_first_run_cache_clear() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let starting = webview_cache::starting_url();
        let main = runtime_capability::tests::window_at(&app, "main", "about:blank");
        main.navigate(starting.clone()).unwrap();
        state.init_boot_committed_document(starting.clone(), false);
        state.web_content_termination.lock().unwrap().pending_gen = Some(state.committed_gen());
        assert!(!reload_terminated_main_after_resume(app.handle(), &state).await);
        assert_eq!(main.url().unwrap(), starting);
        assert!(!state.has_pending_navigation());
    }

    #[tokio::test]
    async fn web_content_termination_preserves_staged_launcher_reopen() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let parked = computers_unavailable_url();
        let main = runtime_capability::tests::window_at(&app, "main", "about:blank");
        main.navigate(parked.clone()).unwrap();
        state.init_boot_committed_document(parked, true);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        close_preflight::stage_pending_navigation_core(
            &state,
            home,
            state::NavigationClaim::Force,
            Default::default(),
        )
        .unwrap();
        let ticket = state.capture_navigation_ticket();
        state.web_content_termination.lock().unwrap().pending_gen = Some(ticket.page_generation);
        assert!(!reload_terminated_main_after_resume(app.handle(), &state).await);
        assert!(state.navigation_ticket_matches(ticket));
        assert!(state.has_pending_navigation());
    }

    #[tokio::test]
    async fn foreground_probe_cannot_report_a_replaced_or_navigating_document() {
        let (_dir, state) = test_state();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let page: url::Url = "https://probe.example/doc".parse().unwrap();
        state.init_boot_committed_document(page.clone(), false);
        let old = main_web_content_probe_generation(app.handle()).unwrap();
        state.reset_main_document(Some(page.clone()), false);
        let current = main_web_content_probe_generation(app.handle()).unwrap();
        assert_ne!(current, old);
        report_main_web_content_terminated(app.handle(), old);
        assert!(!state.has_pending_web_content_termination());
        close_preflight::stage_pending_navigation_core(
            &state,
            page,
            state::NavigationClaim::Force,
            Default::default(),
        )
        .unwrap();
        assert_eq!(main_web_content_probe_generation(app.handle()), None);
        report_main_web_content_terminated(app.handle(), current);
        assert!(!state.has_pending_web_content_termination());
    }

    #[tokio::test]
    async fn web_content_termination_defers_while_suspended_and_reloads_on_resume() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let origin = "https://term-wake.example";
        let remote_url: url::Url = format!("{origin}/notes?w=w-term").parse().unwrap();
        state.devservers.set(
            "dev-term".into(),
            devserver::direct_conn(origin, "tok").unwrap(),
        );
        let _main = runtime_capability::tests::window_at(&app, "main", remote_url.as_str());
        state.set_committed_url_for_test(Some(remote_url.clone()));
        state.set_committed_last_remote_origin(Some((origin.into(), "dev-term".into())));
        let dead_gen = state.committed_gen();

        // While suspended (as on iPad wake before foreground resume finishes),
        // termination records `pending_gen` and must NOT reload immediately.
        state.mobile_suspended.store(true, Ordering::SeqCst);
        state.listeners_proved.store(false, Ordering::SeqCst);
        assert!(
            !on_main_web_content_process_terminated_for_app(app.handle(), &state),
            "termination while suspended must defer reload"
        );
        assert_eq!(
            state.web_content_termination.lock().unwrap().pending_gen,
            Some(dead_gen)
        );
        assert!(
            !reload_terminated_main_after_resume(app.handle(), &state).await,
            "resume hook must stay deferred while still suspended"
        );

        // Once foreground resume proves listeners and clears suspension, the
        // resume hook consumes `pending_gen` and reloads the committed page.
        state.listeners_proved.store(true, Ordering::SeqCst);
        state.mobile_suspended.store(false, Ordering::SeqCst);
        assert!(
            reload_terminated_main_after_resume(app.handle(), &state).await,
            "resume hook must reload terminated main once transport is ready"
        );
        assert_eq!(
            state.web_content_termination.lock().unwrap().pending_gen,
            None
        );

        // A second termination immediately within cooldown is suppressed so a
        // crashing page cannot spin in an infinite reload loop.
        state.web_content_termination.lock().unwrap().pending_gen = Some(dead_gen);
        assert!(
            !reload_terminated_main_after_resume(app.handle(), &state).await,
            "second reload inside cooldown must be suppressed"
        );
        assert_eq!(
            state.web_content_termination.lock().unwrap().pending_gen,
            None
        );
    }

    #[tokio::test]
    async fn web_content_termination_skips_stale_generation_after_newer_commit() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let _main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        state.set_committed_url_for_test(Some(home.clone()));
        let dead_gen = state.committed_gen();

        state.mobile_suspended.store(true, Ordering::SeqCst);
        assert!(!on_main_web_content_process_terminated_for_app(
            app.handle(),
            &state
        ));

        // Simulate a newer document committing before foreground resume finishes.
        commit_navigation(app.handle(), &state, &home, None);
        assert!(state.committed_gen() > dead_gen);

        state.listeners_proved.store(true, Ordering::SeqCst);
        state.mobile_suspended.store(false, Ordering::SeqCst);
        assert!(
            !reload_terminated_main_after_resume(app.handle(), &state).await,
            "stale pending_gen must not reload a newer committed document"
        );
        assert_eq!(
            state.web_content_termination.lock().unwrap().pending_gen,
            None
        );
    }

    #[tokio::test]
    async fn rebuilt_main_for_scene_resets_committed_state_and_clears_termination() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let remote: url::Url = "https://scene-test.example/ws?w=w-1".parse().unwrap();
        let _main = runtime_capability::tests::window_at(&app, "main", remote.as_str());
        state.set_committed_url_for_test(Some(remote));
        state.set_committed_last_remote_origin(Some((
            "https://scene-test.example".into(),
            "gw-scene".into(),
        )));
        let before_gen = state.committed_gen();
        let before_incarnation = state.native_incarnation();
        state.web_content_termination.lock().unwrap().pending_gen = Some(before_gen);

        // Simulate scene disconnect followed by rebuilding main on Computers.
        on_main_window_destroyed(app.handle());
        assert_eq!(
            state.web_content_termination.lock().unwrap().pending_gen,
            None
        );
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        finish_rebuilt_main_for_scene(app.handle(), &state, home.clone());
        assert!(state.committed_gen() > before_gen);
        assert!(state.native_incarnation() > before_incarnation);
        assert_eq!(state.committed_url(), Some(home));
        assert!(state.last_remote_origin_snapshot().is_none());
        assert!(!state.is_computers_error_page());
    }

    async fn assert_scene_teardown_retires_navigation(destroy_first: bool) {
        use close_preflight::{BackRequestPhase, ClosePreflightMode, WaiterAbort};
        use tokio::sync::oneshot;

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let (departure_tx, mut departure_rx) = oneshot::channel();
        let staged = close_preflight::stage_pending_navigation_core(
            &state,
            home.clone(),
            state::NavigationClaim::Force,
            state::StagedNavigationMeta {
                departure_tx: Some(departure_tx),
                ..Default::default()
            },
        )
        .unwrap();
        state.navigation_lock.lock().unwrap().stopping_dispatch = Some(state::PendingStopAttempt {
            dispatch_id: staged.dispatch_id,
            associated_seq: None,
            observed_terminal_error: false,
            observed_commit: None,
        });
        let (reply_tx, mut reply_rx) = oneshot::channel();
        state.back_request.lock().unwrap().phase = BackRequestPhase::Prompting {
            request_id: 1,
            page_generation: staged.committed_gen,
            reply_tx: Some(reply_tx),
        };
        let mut waiter = state.close_preflight.begin_preflight_waiter(
            state.native_incarnation(),
            staged.committed_gen,
            None,
            ClosePreflightMode::Interactive,
        );

        if destroy_first {
            on_main_window_destroyed(app.handle());
        } else {
            finish_rebuilt_main_for_scene(app.handle(), &state, home.clone());
        }
        assert_eq!(departure_rx.try_recv(), Ok(false));
        assert!(!state.has_pending_navigation());
        assert!(state
            .navigation_lock
            .lock()
            .unwrap()
            .stopping_dispatch
            .is_none());
        assert!(matches!(
            state.back_request.lock().unwrap().phase,
            BackRequestPhase::Idle
        ));
        assert_eq!(
            reply_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
        assert_eq!(
            waiter.ack_rx.try_recv(),
            Ok(Err(WaiterAbort::NavigationChanged))
        );
        if destroy_first {
            finish_rebuilt_main_for_scene(app.handle(), &state, home);
        }
    }

    #[tokio::test]
    async fn scene_teardown_on_main_window_destroyed() {
        assert_scene_teardown_retires_navigation(true).await;
    }

    #[tokio::test]
    async fn scene_teardown_on_direct_rebuild() {
        assert_scene_teardown_retires_navigation(false).await;
    }

    #[tokio::test]
    async fn web_content_termination_falls_back_to_computers_when_gateway_recovery_fails() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::SeqCst);
        let fake = Arc::new(platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let origin = "https://gw-fallback.example";
        let remote: url::Url = format!("{origin}/notes?w=w-gw").parse().unwrap();
        let devserver_id = "d".repeat(64);
        let synth_id = gateway::synthesized_row_id("gw-fb", "alice", &devserver_id);
        let main = runtime_capability::tests::window_at(&app, "main", remote.as_str());
        state.set_committed_url_for_test(Some(remote));
        state.set_committed_last_remote_origin(Some((origin.into(), synth_id)));
        let dead_gen = state.committed_gen();
        state.web_content_termination.lock().unwrap().pending_gen = Some(dead_gen);

        assert!(
            fallback_terminated_main_to_computers(app.handle(), &state, "gw-fb").await,
            "failed gateway recovery with terminated WebContent must fall back to Computers"
        );
        assert_eq!(
            state.web_content_termination.lock().unwrap().pending_gen,
            None
        );
        // Without a live WireGuard fabric in the unit fixture, boot_page_url
        // serves the visible native unavailable page (never leaving a black view).
        assert_eq!(main.url().unwrap(), computers_unavailable_url());
        assert!(state.is_computers_error_page());
        assert!(state
            .web_content_termination
            .lock()
            .unwrap()
            .last_reload_at
            .is_none());
    }
}

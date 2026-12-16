//! A `chan-term` launch with a command, `--hold`, `--app-id` or `--title`: the
//! program name a desktop's default terminal runs, with the grammar
//! xdg-terminal-exec drives through `chan-term.desktop`'s `X-TerminalArg*`
//! keys (`chan::term`). One terminal-only window in its own process, with
//! none of the launcher's boot (shims, library stores, the handoff listener,
//! the window watcher, gateways, the update check), so a launch beside a
//! running chan-desktop leaves it alone: the command's exit status, the held
//! window, the app id and the title are the process's.
//!
//! A launch that only runs the user's shell, a bare `chan-term` or one with
//! `--dir` alone, never comes here: it runs as the CLI
//! (`run_as_chan_if_requested`), which opens a throwaway terminal window of
//! the running chan-desktop, and starts the desktop with it when none runs.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chan::term::TerminalLaunch;
use tauri::{Manager, RunEvent};
use uuid::Uuid;

use crate::close_preflight::{
    ack_timeout_for_visibility, backstop_commit_deadline_from, classify_discard_reply,
    classify_prepare_reply, dispatch_finalize_event, dispatch_resume_and_restore_all,
    finalize_timeout_for_visibility, needs_lease_renewal, prompt_single_window_unverified,
    run_window_finalize, run_window_report, verify_commit_gate, ActiveTransferKind, ClaimKind,
    ClosePreflightAction, ClosePreflightDecision, ClosePreflightFinalizeDetail, ClosePreflightMode,
    FinalizeIntent, FinalizeStatus, PrepareStepOutcome, PreparedTarget, ReportTarget,
    ShutdownTargetAction, SupportClassification, WindowClaim, WindowClaimGuard, WindowReportResult,
    WindowSurfaceClass, DESTROY_BARRIER_CLOSE_TIMEOUT, DESTROY_BARRIER_FALLBACK_TIMEOUT,
    DRAIN_DEADLINE, HOST_COMMIT_LEASE_MS, NORMAL_DRAIN_MS,
};
use crate::config::ConfigStore;
use crate::embedded::EmbeddedServer;
use crate::native_dialog::UnconfirmedCloseChoice;
use crate::{serve, AppState};

/// The Tauri label of the one window a `chan-term` launch opens. Its own
/// family: not a watcher label (`local::`, `lib-`), so no bury and no close
/// prompt, and not a devserver control terminal, so no reaping.
pub(crate) const WINDOW_LABEL: &str = "terminal-exec";

/// The program name GTK gives a window without `--app-id`: the class
/// `chan-desktop.desktop`'s `StartupWMClass` names, so the window groups
/// with the desktop's own instead of taking `chan-term` from `argv[0]`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
const DESKTOP_PROGRAM_NAME: &str = "chan-desktop";

/// The launch when this process runs as `chan-term` (`argv[0]`, or `$ARGV0`
/// under an AppImage), read before any GUI setup: `--help`, `--version` and
/// a usage error print and exit here ([`chan::term::parse_or_exit`]). `None`
/// for every other name.
pub fn launch_if_invoked() -> Option<TerminalLaunch> {
    if !chan::term::invoked_as_term(&chan_shell::invoked_arg0()) {
        return None;
    }
    Some(chan::term::parse_or_exit(std::env::args_os().skip(1)))
}

/// The process exit code for the command's exit. A signal death reads as 1
/// through `wire_code`, and a status the registry could not observe is not a
/// success either.
pub fn process_exit_code(exit: &chan_server::TerminalExit) -> i32 {
    exit.wire_code()
        .map_or(1, |code| i32::try_from(code).unwrap_or(1))
}

/// `--title`, else the program's name, else `Terminal`.
pub fn default_title(launch: &TerminalLaunch) -> String {
    if let Some(title) = &launch.title {
        return title.clone();
    }
    launch
        .command
        .as_ref()
        .and_then(|argv| argv.first())
        .map(|argv0| {
            Path::new(argv0)
                .file_name()
                .unwrap_or(argv0)
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_else(|| "Terminal".to_string())
}

/// The argv a New Window sibling starts with: the same directory and app id,
/// the shell rather than the command, no title and no hold.
pub fn sibling_args(dir: &Path, app_id: Option<&str>) -> Vec<OsString> {
    let mut dir_arg = OsString::from("--dir=");
    dir_arg.push(dir);
    let mut args = vec![dir_arg];
    if let Some(app_id) = app_id {
        args.push(format!("--app-id={app_id}").into());
    }
    args
}

/// Resolve `argv[0]` the way execvp will: as a path when it carries a separator
/// (relative to `cwd`), else as the first executable match on `path`. Run
/// before any window opens so a missing program fails with the shell's 127
/// instead of a window sitting on a spawn error.
pub fn preflight_command(
    argv0: &OsStr,
    path: Option<&OsStr>,
    cwd: &Path,
    is_executable: impl Fn(&Path) -> bool,
) -> Result<(), String> {
    let candidate = Path::new(argv0);
    let name = candidate.display();
    if candidate.components().count() > 1 {
        let full = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            cwd.join(candidate)
        };
        return if is_executable(&full) {
            Ok(())
        } else {
            Err(format!("{name}: not an executable file"))
        };
    }
    let found = path.is_some_and(|path| {
        std::env::split_paths(path).any(|dir| is_executable(&dir.join(candidate)))
    });
    if found {
        Ok(())
    } else {
        Err(format!("{name}: command not found"))
    }
}

fn executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The live state of a `chan-term` launch, managed on the Tauri app so
/// the exit watcher, the run loop and New Window read one record.
pub(crate) struct TerminalMode {
    launch: TerminalLaunch,
    /// The resolved start directory, which a sibling launch inherits.
    cwd: PathBuf,
    /// The `/exec` tenant prefix once mounted; the exit watcher polls it.
    prefix: OnceLock<String>,
    /// The command's exit code once seen, so a window closed after `--hold`
    /// still ends the process with it.
    exit_code: Mutex<Option<i32>>,
}

impl TerminalMode {
    /// Recorded command exit code once observed, defaulting to `0`.
    pub(crate) fn exit_code(&self) -> i32 {
        self.exit_code.lock().unwrap().unwrap_or(0)
    }
}

/// Open the launch's window in this process. Ends the process on a failure
/// before the event loop runs; otherwise returns when the event loop ends.
pub fn run(launch: TerminalLaunch) {
    let cwd = chan::term::start_dir(&launch);
    if let Err(e) = run_window(launch, cwd) {
        fatal(1, &e);
    }
}

fn fatal(code: i32, message: &str) -> ! {
    eprintln!("{}: {message}", chan::term::NAME);
    std::process::exit(code)
}

fn run_window(launch: TerminalLaunch, cwd: PathBuf) -> Result<(), String> {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    set_gtk_program_name(launch.app_id.as_deref().unwrap_or(DESKTOP_PROGRAM_NAME));
    if let Some(argv) = &launch.command {
        if let Err(e) = preflight_command(
            &argv[0],
            std::env::var_os("PATH").as_deref(),
            &cwd,
            executable_file,
        ) {
            fatal(127, &e);
        }
    }
    let store = ConfigStore::new().map_err(|e| format!("initializing the config store: {e}"))?;
    let state = Arc::new(AppState::with_store(Arc::new(Mutex::new(store))));
    let mode = Arc::new(TerminalMode {
        launch,
        cwd,
        prefix: OnceLock::new(),
        exit_code: Mutex::new(None),
    });
    let state_for_setup = Arc::clone(&state);
    let mode_for_setup = Arc::clone(&mode);
    let mode_for_run = Arc::clone(&mode);
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri_plugin_opener::Builder::new()
                .open_js_links_on_click(false)
                .build(),
        );
    // Registered so the updater's state exists for the shared command table;
    // nothing in this mode starts a check. FreeBSD has no updater.
    #[cfg(not(target_os = "freebsd"))]
    let app = app.plugin(tauri_plugin_updater::Builder::new().build());
    let app = app
        .manage(state)
        .manage(mode)
        .setup(move |app| {
            crate::install_app_menu(app.handle())?;
            #[cfg(target_os = "macos")]
            crate::fix_macos_login_path();
            let embedded = tauri::async_runtime::block_on(EmbeddedServer::start_terminal_only(
                crate::terminal_opacity::config_hook(app.handle().clone()),
            ))
            .unwrap_or_else(|e| fatal(126, &format!("starting the terminal host: {e}")));
            let _ = state_for_setup.embedded.set(embedded);
            let embedded = state_for_setup
                .embedded()
                .expect("the terminal host was just installed");
            let program = mode_for_setup.launch.command.clone();
            let (url, prefix) = tauri::async_runtime::block_on(
                embedded.open_terminal_with_program(program, mode_for_setup.cwd.clone()),
            )
            .unwrap_or_else(|e| fatal(126, &format!("opening the terminal: {e}")));
            let _ = mode_for_setup.prefix.set(prefix.clone());
            let title = default_title(&mode_for_setup.launch);
            if let Err(e) = tauri::async_runtime::block_on(serve::spawn_terminal_mode_window(
                app.handle().clone(),
                &title,
                &url,
            )) {
                let _ = tauri::async_runtime::block_on(embedded.close_terminal_tenant(&prefix));
                fatal(1, &format!("opening the terminal window: {e}"));
            }
            spawn_exit_watcher(
                app.handle().clone(),
                Arc::clone(&state_for_setup),
                Arc::clone(&mode_for_setup),
            );
            Ok(())
        })
        .invoke_handler(crate::app_invoke_handler())
        .build(crate::app_context())
        .map_err(|e| format!("building the terminal window application: {e}"))?;
    app.run(move |app, event| {
        if let RunEvent::WindowEvent {
            label,
            event: tauri::WindowEvent::Destroyed,
            ..
        } = &event
        {
            app.state::<Arc<AppState>>()
                .close_preflight
                .destroy_barriers
                .mark_destroyed(label);
        }
        // The last window is gone (the close button, Ctrl+D on an exited tab
        // under --hold, Cmd+W): drain the tenant and exit with the command's
        // code when it is known. An exit the watcher requested carries its own
        // code and passes.
        if let RunEvent::ExitRequested {
            code: None, api, ..
        } = event
        {
            api.prevent_exit();
            let code = mode_for_run.exit_code();
            begin_terminal_mode_shutdown(app.clone(), code, false);
        }
    });
    Ok(())
}

/// Tear down a `chan-term` process with exit status `code`.
///
/// When `keep_promised` is true (or an earlier keep-on-device decision has not
/// yet observed a verified clean exit), gracefully closes open windows via
/// `DestroyBarrier` and verifies Windows WebView2 storage flush before
/// stopping the embedded server. Otherwise stops the embedded server and exits
/// directly.
pub(crate) fn begin_terminal_mode_shutdown(app: tauri::AppHandle, code: i32, keep_promised: bool) {
    let state = Arc::clone(app.state::<Arc<AppState>>().inner());
    if keep_promised {
        state.close_preflight.webview2.note_keep_promised();
    }
    if state.shutdown_started.swap(true, Ordering::SeqCst) {
        return;
    }
    state.quit_confirmed.store(true, Ordering::SeqCst);
    state.close_preflight.seal_shutdown_admission();
    let effective_keep = state
        .close_preflight
        .webview2
        .effective_keep_promised(keep_promised);
    {
        let mut shutdown = state
            .close_preflight
            .shutdown
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let _ = shutdown.try_begin_direct_draining(
            &state.close_preflight.claims,
            ShutdownTargetAction::Exit(code),
            effective_keep,
        );
    }
    tauri::async_runtime::spawn(async move {
        if effective_keep {
            graceful_close_terminal_mode_windows(&app, &state).await;
        }
        serve::stop_all(&state).await;
        {
            let mut shutdown = state
                .close_preflight
                .shutdown
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            let _ = shutdown.finish_draining_to_exiting();
        }
        app.exit(code);
    });
}

async fn remaining_window_labels(app: &tauri::AppHandle) -> Vec<String> {
    let app_for_main = app.clone();
    crate::window_ops::on_main(app, move || {
        let mut labels: Vec<String> = app_for_main.webview_windows().keys().cloned().collect();
        labels.sort();
        labels
    })
    .await
    .unwrap_or_default()
}

async fn graceful_close_terminal_mode_windows(app: &tauri::AppHandle, state: &Arc<AppState>) {
    let barrier = {
        let app_for_main = app.clone();
        let state_for_main = Arc::clone(state);
        crate::window_ops::on_main(app, move || {
            #[cfg(windows)]
            for window in app_for_main.webview_windows().values() {
                crate::close_preflight::webview2_windows::register_tauri_window(
                    &state_for_main.close_preflight.webview2,
                    window,
                );
            }
            let labels: Vec<String> = app_for_main.webview_windows().keys().cloned().collect();
            let registration = state_for_main
                .close_preflight
                .destroy_barriers
                .register(labels.clone());
            for label in &labels {
                if let Some(window) = app_for_main.get_webview_window(label) {
                    let _ = window.close();
                }
            }
            registration
        })
        .await
    };
    let remaining = match barrier {
        Ok(registration) => {
            let pending = registration.wait_all(DESTROY_BARRIER_CLOSE_TIMEOUT).await;
            if !pending.is_empty() {
                let app_for_fallback = app.clone();
                let labels_for_fallback = pending.clone();
                let _ = crate::window_ops::on_main(app, move || {
                    for label in &labels_for_fallback {
                        if let Some(window) = app_for_fallback.get_webview_window(label) {
                            let _ = window.destroy();
                        }
                    }
                })
                .await;
                registration
                    .wait_all(DESTROY_BARRIER_FALLBACK_TIMEOUT)
                    .await
            } else {
                pending
            }
        }
        Err(error) => {
            tracing::warn!(%error, "scheduling terminal-mode graceful close failed");
            remaining_window_labels(app).await
        }
    };

    #[cfg(windows)]
    {
        let _ = remaining;
        state
            .close_preflight
            .webview2
            .wait_all_exits(crate::close_preflight::WEBVIEW2_EXIT_TIMEOUT)
            .await;
        let remaining = remaining_window_labels(app).await;
        let mut proof = state
            .close_preflight
            .webview2
            .evaluate_and_update_keep_flag(&remaining);
        if matches!(
            proof,
            crate::close_preflight::TeardownFlushProof::Unverified(
                crate::close_preflight::UnverifiedFlushReason::FlushTimeout(_)
            )
        ) {
            state
                .close_preflight
                .webview2
                .wait_all_exits(crate::close_preflight::WEBVIEW2_STORAGE_FALLBACK_TIMEOUT)
                .await;
            let remaining = remaining_window_labels(app).await;
            proof = state
                .close_preflight
                .webview2
                .evaluate_and_update_keep_flag(&remaining);
        }
        if proof != crate::close_preflight::TeardownFlushProof::VerifiedClean {
            tracing::warn!(?proof, "terminal-mode WebView2 flush proof was unverified");
        }
        let _ = crate::window_ops::on_main(app, || {
            crate::close_preflight::webview2_windows::retire_all_tokens_on_main();
        })
        .await;
    }
    #[cfg(not(windows))]
    {
        let _ = state
            .close_preflight
            .webview2
            .evaluate_and_update_keep_flag(&remaining);
    }
}

/// Start interactive close preflight for `"terminal-exec"` on a user close
/// request, serialized with the command exit watcher through `WindowClaim`.
pub(crate) fn request_terminal_exec_close(app: tauri::AppHandle) {
    let state = Arc::clone(app.state::<Arc<AppState>>().inner());
    let code = app
        .try_state::<Arc<TerminalMode>>()
        .map(|mode| mode.exit_code())
        .unwrap_or(0);
    tauri::async_runtime::spawn(async move {
        run_terminal_exec_close_preflight(app, state, code).await;
    });
}

fn try_claim_terminal_exec(
    state: &AppState,
    op_id: Uuid,
    native_incarnation: u64,
    started_gen: u64,
    document_id: Option<String>,
) -> Option<WindowClaimGuard> {
    if state.is_shutdown_admission_sealed() {
        return None;
    }
    // Strict lock order: `shutdown -> window_claims`.
    let shutdown = state
        .close_preflight
        .shutdown
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    if !shutdown.can_claim_non_quit() {
        return None;
    }
    state
        .close_preflight
        .claims
        .claim_single(
            WINDOW_LABEL.to_string(),
            WindowClaim {
                op_id,
                kind: ClaimKind::SingleClose,
                native_incarnation,
                document_id,
                started_gen,
                invalidated: false,
            },
        )
        .ok()
}

fn dispatch_restore_best_effort(
    app: &tauri::AppHandle,
    op_id: Uuid,
    document_id: &str,
    prepared: Option<&PreparedTarget>,
) {
    if let Some(target) = prepared {
        dispatch_resume_and_restore_all(app, std::slice::from_ref(target));
        return;
    }
    if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
        let detail = ClosePreflightFinalizeDetail::resume_and_restore(
            op_id.to_string(),
            Uuid::new_v4().to_string(),
            document_id.to_string(),
        );
        let _ = dispatch_finalize_event(&window, &detail);
    }
}

fn raise_terminal_exec(app: &tauri::AppHandle) {
    crate::launcher_panel::hide_for_host(app, WINDOW_LABEL);
    let app_for_raise = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(window) = app_for_raise.get_webview_window(WINDOW_LABEL) {
            let _ = crate::raise::raise_window(&window);
        }
    });
}

async fn prompt_unverified_terminal_exec(
    app: &tauri::AppHandle,
    window_title: String,
    reason: String,
) -> UnconfirmedCloseChoice {
    raise_terminal_exec(app);
    let parent = app.get_webview_window(WINDOW_LABEL);
    tokio::task::spawn_blocking(move || {
        prompt_single_window_unverified(
            parent.as_ref(),
            "Close Terminal?",
            &window_title,
            &reason,
            crate::close_preflight::ActiveTransferKind::None,
            "Close without these edits",
        )
    })
    .await
    .unwrap_or(UnconfirmedCloseChoice::KeepEditing)
}

async fn run_terminal_exec_close_preflight(app: tauri::AppHandle, state: Arc<AppState>, code: i32) {
    if state.close_preflight.is_draining_or_exiting() || state.is_shutdown_admission_sealed() {
        return;
    }

    let classification = state
        .close_preflight
        .registry
        .support_for_window(WINDOW_LABEL, WindowSurfaceClass::ControlOrTerminalExec);

    let (native_incarnation, started_gen, expected_document_id) = match classification {
        SupportClassification::UnsupportedOlder => {
            begin_terminal_mode_shutdown(app, code, false);
            return;
        }
        SupportClassification::Unverified(reason) => {
            let snapshot = state.close_preflight.registry.snapshot_window(WINDOW_LABEL);
            let (inc, started_gen) = snapshot
                .as_ref()
                .map(|snap| (snap.native_incarnation, snap.started_gen))
                .unwrap_or((0, 0));
            let op_id = Uuid::new_v4();
            let Some(claim_guard) = try_claim_terminal_exec(&state, op_id, inc, started_gen, None)
            else {
                return;
            };
            let title = app
                .get_webview_window(WINDOW_LABEL)
                .and_then(|window| window.title().ok())
                .filter(|title| !title.trim().is_empty())
                .unwrap_or_else(|| "Terminal".to_string());
            let choice = prompt_unverified_terminal_exec(&app, title, reason.description()).await;
            if choice == UnconfirmedCloseChoice::CloseWithoutEdits
                && state
                    .close_preflight
                    .claims
                    .verify_claims(op_id, &[(WINDOW_LABEL.to_string(), inc, started_gen)])
                    .is_ok()
            {
                drop(claim_guard);
                begin_terminal_mode_shutdown(app, code, false);
            }
            return;
        }
        SupportClassification::Current {
            native_incarnation,
            started_gen,
            document_id,
        } => (native_incarnation, started_gen, document_id),
    };

    let op_id = Uuid::new_v4();
    let Some(claim_guard) = try_claim_terminal_exec(
        &state,
        op_id,
        native_incarnation,
        started_gen,
        expected_document_id.clone(),
    ) else {
        return;
    };

    let Some(window) = app.get_webview_window(WINDOW_LABEL) else {
        drop(claim_guard);
        begin_terminal_mode_shutdown(app, code, false);
        return;
    };

    let visible = window.is_visible().unwrap_or(true);
    let focused = window.is_focused().unwrap_or(false);
    let minimized = window.is_minimized().unwrap_or(false);
    let window_title = window
        .title()
        .ok()
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| "Terminal".to_string());
    let active_transfer = if state
        .embedded()
        .is_some_and(|embedded| embedded.window_has_active_transfer(WINDOW_LABEL))
    {
        ActiveTransferKind::Local
    } else {
        ActiveTransferKind::None
    };

    let target = ReportTarget {
        native_incarnation,
        started_gen,
        expected_document_id,
    };
    let app_for_asking = app.clone();
    let report_result = run_window_report(
        &state.close_preflight.registry,
        window.label(),
        &target,
        ClosePreflightAction::Close,
        ClosePreflightMode::Interactive,
        NORMAL_DRAIN_MS,
        active_transfer,
        ack_timeout_for_visibility(visible, focused, minimized),
        DRAIN_DEADLINE,
        |detail| crate::close_preflight::dispatch_preflight_event(&window, detail),
        move |_| raise_terminal_exec(&app_for_asking),
    )
    .await;

    let (document_id, report) = match report_result {
        WindowReportResult::Reported {
            document_id,
            report,
        } => (document_id, report),
        WindowReportResult::Unverified(reason) => {
            let choice =
                prompt_unverified_terminal_exec(&app, window_title, reason.description()).await;
            if choice == UnconfirmedCloseChoice::CloseWithoutEdits
                && state
                    .close_preflight
                    .claims
                    .verify_claims(
                        op_id,
                        &[(WINDOW_LABEL.to_string(), native_incarnation, started_gen)],
                    )
                    .is_ok()
            {
                drop(claim_guard);
                begin_terminal_mode_shutdown(app, code, false);
            }
            return;
        }
    };

    let decision = match report.parsed_decision() {
        Some(ClosePreflightDecision::Cancel) | None => return,
        Some(decision) => decision,
    };

    let finalize_timeout = finalize_timeout_for_visibility(visible, focused, minimized);
    let (prepared, disarm_sent, keep_promised) = match decision {
        ClosePreflightDecision::Clean | ClosePreflightDecision::KeepOnDevice => {
            let keep_promised = decision == ClosePreflightDecision::KeepOnDevice;
            let disarm_sent = Instant::now();
            let detail = ClosePreflightFinalizeDetail::freeze_and_verify(
                op_id.to_string(),
                String::new(),
                document_id.clone(),
                FinalizeIntent::KeepOnDevice,
                true,
                report.document_edit_revision,
                report.expected_protected_tab_lifetime_ids(),
                report.target_tokens(),
            );
            let reply = match run_window_finalize(
                &state.close_preflight.registry,
                window.label(),
                native_incarnation,
                started_gen,
                detail,
                finalize_timeout,
                |d| dispatch_finalize_event(&window, d),
            )
            .await
            {
                Ok(reply) => reply,
                Err(error) => {
                    tracing::warn!(?error, "terminal-exec freeze_and_verify transport failed");
                    dispatch_restore_best_effort(&app, op_id, &document_id, None);
                    raise_terminal_exec(&app);
                    return;
                }
            };
            match classify_prepare_reply(FinalizeIntent::KeepOnDevice, true, reply) {
                PrepareStepOutcome::Frozen {
                    short_lease_disarmed: true,
                    verified_targets,
                    ..
                } => (
                    PreparedTarget {
                        label: WINDOW_LABEL.to_string(),
                        native_incarnation,
                        started_gen,
                        operation_id: op_id.to_string(),
                        document_id: document_id.clone(),
                        intent: FinalizeIntent::KeepOnDevice,
                        short_lease_disarmed: true,
                        status: FinalizeStatus::FrozenOk,
                        verified_targets,
                        needs_abort_restore: true,
                    },
                    disarm_sent,
                    keep_promised,
                ),
                other => {
                    tracing::warn!(?other, "terminal-exec keep/clean prepare did not commit");
                    dispatch_restore_best_effort(&app, op_id, &document_id, None);
                    raise_terminal_exec(&app);
                    return;
                }
            }
        }
        ClosePreflightDecision::Discard => {
            let freeze_sent = Instant::now();
            let host_commit_deadline = freeze_sent + Duration::from_millis(HOST_COMMIT_LEASE_MS);
            let freeze_detail = ClosePreflightFinalizeDetail::freeze_and_verify(
                op_id.to_string(),
                String::new(),
                document_id.clone(),
                FinalizeIntent::Discard,
                false,
                report.document_edit_revision,
                report.expected_protected_tab_lifetime_ids(),
                report.target_tokens(),
            );
            let freeze_reply = match run_window_finalize(
                &state.close_preflight.registry,
                window.label(),
                native_incarnation,
                started_gen,
                freeze_detail,
                finalize_timeout,
                |d| dispatch_finalize_event(&window, d),
            )
            .await
            {
                Ok(reply) => reply,
                Err(error) => {
                    tracing::warn!(?error, "terminal-exec discard freeze transport failed");
                    dispatch_restore_best_effort(&app, op_id, &document_id, None);
                    raise_terminal_exec(&app);
                    return;
                }
            };
            let (mut prepared, skip_discard_step) =
                match classify_prepare_reply(FinalizeIntent::Discard, false, freeze_reply) {
                    PrepareStepOutcome::Frozen {
                        short_lease_disarmed,
                        verified_targets,
                        skip_discard_step,
                    } => (
                        PreparedTarget {
                            label: WINDOW_LABEL.to_string(),
                            native_incarnation,
                            started_gen,
                            operation_id: op_id.to_string(),
                            document_id: document_id.clone(),
                            intent: FinalizeIntent::Discard,
                            short_lease_disarmed,
                            status: FinalizeStatus::FrozenOk,
                            verified_targets,
                            needs_abort_restore: true,
                        },
                        skip_discard_step,
                    ),
                    other => {
                        tracing::warn!(?other, "terminal-exec discard freeze did not commit");
                        dispatch_restore_best_effort(&app, op_id, &document_id, None);
                        raise_terminal_exec(&app);
                        return;
                    }
                };
            let disarm_sent = if skip_discard_step {
                freeze_sent
            } else {
                if needs_lease_renewal(host_commit_deadline, finalize_timeout, Instant::now()) {
                    let renew_detail = ClosePreflightFinalizeDetail::renew_lease(
                        op_id.to_string(),
                        String::new(),
                        document_id.clone(),
                    );
                    match run_window_finalize(
                        &state.close_preflight.registry,
                        window.label(),
                        native_incarnation,
                        started_gen,
                        renew_detail,
                        finalize_timeout,
                        |d| dispatch_finalize_event(&window, d),
                    )
                    .await
                    {
                        Ok(reply) if reply.status == FinalizeStatus::LeaseRenewed => {}
                        other => {
                            tracing::warn!(?other, "terminal-exec discard lease renewal failed");
                            dispatch_restore_best_effort(
                                &app,
                                op_id,
                                &document_id,
                                Some(&prepared),
                            );
                            raise_terminal_exec(&app);
                            return;
                        }
                    }
                }
                let discard_sent = Instant::now();
                let discard_detail = ClosePreflightFinalizeDetail::commit_discard(
                    op_id.to_string(),
                    String::new(),
                    document_id.clone(),
                    report.document_edit_revision,
                    prepared.verified_targets.clone(),
                );
                let discard_reply = match run_window_finalize(
                    &state.close_preflight.registry,
                    window.label(),
                    native_incarnation,
                    started_gen,
                    discard_detail,
                    finalize_timeout,
                    |d| dispatch_finalize_event(&window, d),
                )
                .await
                {
                    Ok(reply) => reply,
                    Err(error) => {
                        tracing::warn!(?error, "terminal-exec commit_discard transport failed");
                        dispatch_restore_best_effort(&app, op_id, &document_id, Some(&prepared));
                        raise_terminal_exec(&app);
                        return;
                    }
                };
                match classify_discard_reply(discard_reply) {
                    PrepareStepOutcome::Discarded {
                        short_lease_disarmed: true,
                        verified_targets,
                    } => {
                        prepared.status = FinalizeStatus::DiscardedOk;
                        prepared.short_lease_disarmed = true;
                        prepared.verified_targets = verified_targets;
                        discard_sent
                    }
                    other => {
                        tracing::warn!(?other, "terminal-exec commit_discard did not commit");
                        dispatch_restore_best_effort(&app, op_id, &document_id, Some(&prepared));
                        raise_terminal_exec(&app);
                        return;
                    }
                }
            };
            (prepared, disarm_sent, false)
        }
        ClosePreflightDecision::Cancel => return,
    };

    let commit_deadline = backstop_commit_deadline_from(disarm_sent);
    let gate_ok = verify_commit_gate(
        std::slice::from_ref(&prepared),
        false,
        None,
        Some(commit_deadline),
        Instant::now(),
    );
    let claims_ok = state.close_preflight.claims.verify_claims(
        op_id,
        &[(WINDOW_LABEL.to_string(), native_incarnation, started_gen)],
    );
    if gate_ok.is_err() || claims_ok.is_err() {
        tracing::warn!(
            ?gate_ok,
            ?claims_ok,
            "terminal-exec commit gate refused close"
        );
        dispatch_restore_best_effort(&app, op_id, &document_id, Some(&prepared));
        raise_terminal_exec(&app);
        return;
    }

    // Informational commit notification; correctness is already proved by
    // `short_lease_disarmed == true` from the bounded prepare/discard reply.
    let commit_detail = ClosePreflightFinalizeDetail::commit_point(
        op_id.to_string(),
        Uuid::new_v4().to_string(),
        document_id,
    );
    let _ = dispatch_finalize_event(&window, &commit_detail);

    // Release the window claim before transitioning into draining shutdown so
    // `ShutdownCoordinator::try_begin_direct_draining` observes no live claims.
    drop(claim_guard);
    begin_terminal_mode_shutdown(app, code, keep_promised);
}

/// Poll the tenant for the command's exit. The devserver control terminal
/// polls its tenant once a second; here a fifth of that keeps the lag after
/// `exit` under what a user notices, and the read is a lock and a map lookup.
fn spawn_exit_watcher(app: tauri::AppHandle, state: Arc<AppState>, mode: Arc<TerminalMode>) {
    tauri::async_runtime::spawn(async move {
        const POLL: Duration = Duration::from_millis(200);
        loop {
            tokio::time::sleep(POLL).await;
            let Some(prefix) = mode.prefix.get() else {
                continue;
            };
            let Some(exit) = state
                .embedded()
                .and_then(|embedded| embedded.control_terminal_exit(prefix))
            else {
                continue;
            };
            let code = process_exit_code(&exit);
            *mode.exit_code.lock().unwrap() = Some(code);
            tracing::info!(exit = %exit, code, hold = mode.launch.hold, "the terminal's program exited");
            if !mode.launch.hold {
                run_terminal_exec_close_preflight(app, state, code).await;
            }
            // Latch once on exit: on Keep editing the window remains open in
            // effective `--hold` mode and a later close reads `*mode.exit_code`.
            return;
        }
    });
}

/// New Window from a `chan-term` window: another `chan-term` with the same
/// `--dir` and `--app-id`. With an app id it is a process of its own, which
/// groups the windows under one class; without one it is a shell launch, which
/// opens in the running chan-desktop, or starts it.
pub(crate) fn spawn_sibling(mode: &TerminalMode) {
    let exe = sibling_executable();
    let args = sibling_args(&mode.cwd, mode.launch.app_id.as_deref());
    match sibling_command(&exe, &args, std::env::vars_os()).spawn() {
        Ok(mut child) => {
            // Reap what was spawned so it never lingers as a zombie: on unix
            // the first child, which exits once it has forked the sibling.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => {
            tracing::warn!(exe = %exe.display(), error = %e, "starting a sibling terminal window failed")
        }
    }
}

/// On unix the sibling is the executable itself, with no shell between, so
/// starting it needs nothing a desktop may lack. It must run as `chan-term`,
/// and off Windows its `argv[0]` names it, which the command sets; an
/// AppImage's runtime exports the `argv[0]` it is run with as the `$ARGV0` its
/// own process reads. An `$ARGV0` set here would name neither, since off
/// Windows one names a process only from the mount of the AppImage that set
/// it ([`chan_shell::shim_argv0`]). It is no child of this process
/// ([`leave_this_process`]): Omarchy's Super+Return reads the cwd of the
/// focused window's newest child and expects a shell there, not another
/// chan-desktop. It leads a process group of its own and reads `/dev/null`,
/// so a terminal this process was started from reaches it with neither its
/// interrupt keys nor its input. An AppImage sibling is the AppImage again,
/// so it is handed the environment the user had rather than `parent`, this
/// process's, whose search paths name this process's mount
/// ([`chan_server::hand_appimage_host_env`]). Windows has no `arg0`, so there
/// `$ARGV0` names the sibling, as it names the `chan` and `cs` shims.
fn sibling_command(
    exe: &Path,
    args: &[OsString],
    parent: impl IntoIterator<Item = (OsString, OsString)>,
) -> std::process::Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut command = std::process::Command::new(exe);
        command
            .arg0(chan::term::NAME)
            .args(args)
            .stdin(std::process::Stdio::null())
            .process_group(0);
        chan_server::hand_appimage_host_env(&mut command, parent);
        // SAFETY: the hook forks and exits only; see `leave_this_process`.
        unsafe { command.pre_exec(leave_this_process) };
        command
    }
    #[cfg(not(unix))]
    {
        let _ = parent.into_iter();
        let mut command = std::process::Command::new(exe);
        command.args(args).env("ARGV0", chan::term::NAME);
        command
    }
}

/// The sibling's hook between fork and exec: fork once more and end the first
/// child, so what goes on to exec is a process whose parent has exited, which
/// the system hands to init or the nearest subreaper, as a shell's `cmd &`
/// that exits at once did. The spawn still reports an exec failure: the pipe
/// it reads closes only at the second child's exec, or carries its error.
#[cfg(unix)]
fn leave_this_process() -> std::io::Result<()> {
    unsafe extern "C" {
        // `pid_t` is a 32-bit int on every unix chan builds for.
        fn fork() -> i32;
        fn _exit(status: std::os::raw::c_int) -> !;
    }
    // SAFETY: this runs in the child the spawn forked, which has one thread.
    // The at-fork handlers this `fork` runs take only locks the spawn's own
    // fork left released, and `_exit` runs no handler at all.
    match unsafe { fork() } {
        -1 => Err(std::io::Error::last_os_error()),
        0 => Ok(()),
        _ => unsafe { _exit(0) },
    }
}

/// The executable a sibling starts: this process's own AppImage when it runs
/// from one, since its inner binary lives on a mount that ends with this
/// process, else this executable.
fn sibling_executable() -> PathBuf {
    #[cfg(unix)]
    if let Some(appimage) = crate::cs_install::appimage_path() {
        return appimage;
    }
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("chan-desktop"))
}

/// Make `app_id` the GLib program name before GTK initialises. tauri passes
/// no GTK application id, so GTK 3 derives the Wayland app_id and the X11
/// class from the program name, which GLib otherwise takes from `argv[0]`
/// (`chan-term`, a name no desktop entry's `StartupWMClass` names).
/// libglib-2.0 is already linked through gtk-rs's sys crates, so a raw
/// declaration costs no new crate, the route `linux_gui_stack` takes for
/// `access`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn set_gtk_program_name(app_id: &str) {
    use std::ffi::CString;
    use std::os::raw::c_char;
    unsafe extern "C" {
        fn g_set_prgname(prgname: *const c_char);
    }
    let Ok(name) = CString::new(app_id) else {
        tracing::warn!(
            app_id,
            "an app id with an interior NUL cannot be the program name"
        );
        return;
    };
    // SAFETY: GLib copies the string. Called once, on the main thread, before
    // gtk_init runs inside tauri::Builder::build, which is what makes GTK keep
    // it as the program name.
    unsafe { g_set_prgname(name.as_ptr()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chan::term::Invocation;

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn launch(items: &[&str]) -> TerminalLaunch {
        match chan::term::parse(args(items)) {
            Ok(Invocation::Launch(launch)) => launch,
            other => panic!("{items:?} is not a launch: {other:?}"),
        }
    }

    #[test]
    fn exit_code_mirrors_the_command_status() {
        use chan_server::TerminalExit;
        assert_eq!(process_exit_code(&TerminalExit::Code { code: 0 }), 0);
        assert_eq!(process_exit_code(&TerminalExit::Code { code: 3 }), 3);
    }

    #[test]
    fn a_signal_death_and_an_unknown_status_exit_nonzero() {
        use chan_server::TerminalExit;
        assert_eq!(
            process_exit_code(&TerminalExit::Signal {
                signal: "SIGKILL".into()
            }),
            1
        );
        assert_eq!(process_exit_code(&TerminalExit::Unknown), 1);
    }

    #[test]
    fn the_default_title_is_the_program_name_or_terminal() {
        assert_eq!(default_title(&launch(&["--dir=/x"])), "Terminal");
        assert_eq!(
            default_title(&launch(&["-e", "/usr/bin/btop", "-p"])),
            "btop"
        );
        assert_eq!(default_title(&launch(&["-e", "btop"])), "btop");
        assert_eq!(
            default_title(&launch(&["--title=Omarchy", "-e", "bash", "-c", "x"])),
            "Omarchy"
        );
    }

    #[test]
    fn a_sibling_launch_keeps_the_directory_and_app_id_and_runs_the_shell() {
        assert_eq!(
            sibling_args(Path::new("/w"), Some("org.x")),
            args(&["--dir=/w", "--app-id=org.x"])
        );
        assert_eq!(sibling_args(Path::new("/w"), None), args(&["--dir=/w"]));
        let sibling = launch(
            &sibling_args(Path::new("/w"), Some("org.x"))
                .iter()
                .map(|arg| arg.to_str().unwrap())
                .collect::<Vec<_>>(),
        );
        assert_eq!(sibling.dir, Some(PathBuf::from("/w")));
        assert_eq!(sibling.app_id.as_deref(), Some("org.x"));
        assert_eq!(sibling.command, None);
        assert!(!sibling.hold);
        assert_eq!(sibling.title, None);
    }

    /// The sibling runs the executable itself, a plain binary and an AppImage
    /// alike, with the argv as given and no shell between; its `argv[0]`,
    /// which the command sets apart from the program, is read by the started
    /// sibling's test below.
    #[cfg(unix)]
    #[test]
    fn a_sibling_runs_the_executable_itself() {
        let argv = args(&["--dir=/w x", "--app-id=org.x"]);
        for exe in ["/usr/bin/chan-desktop", "/opt/Chan.AppImage"] {
            let command = sibling_command(Path::new(exe), &argv, Vec::new());
            assert_eq!(command.get_program(), exe);
            assert_eq!(
                command
                    .get_args()
                    .map(OsStr::to_os_string)
                    .collect::<Vec<_>>(),
                argv
            );
        }
    }

    /// An AppImage sibling is the AppImage again: it gets the user's search
    /// paths and none of this process's mount, after the parent's own re-exec
    /// directory too, with and without a user `LD_LIBRARY_PATH`, and no
    /// `$ARGV0` of this process, since its runtime sets its own. A sibling of
    /// a desktop that is no AppImage keeps the parent's environment whole.
    #[cfg(unix)]
    #[test]
    fn an_appimage_sibling_gets_the_users_environment_not_this_mount() {
        let mount = "/tmp/.mount_ChanPAR";
        let ld = [
            "usr/lib/",
            "usr/lib/i386-linux-gnu/",
            "usr/lib/x86_64-linux-gnu/",
            "usr/lib32/",
            "usr/lib64/",
            "lib/",
            "lib/i386-linux-gnu/",
            "lib/x86_64-linux-gnu/",
            "lib32/",
            "lib64/",
        ]
        .map(|entry| format!("{mount}/{entry}"))
        .join(":");
        let parent = |user_ld: &str| -> Vec<(OsString, OsString)> {
            [
                ("APPDIR", mount.to_string()),
                ("APPIMAGE", "/opt/Chan.AppImage".to_string()),
                ("ARGV0", "chan-term".to_string()),
                (
                    "LD_LIBRARY_PATH",
                    format!("/usr/lib/x86_64-linux-gnu:{ld}:{user_ld}"),
                ),
                (
                    "XDG_DATA_DIRS",
                    format!("{mount}/usr/share/:{mount}/usr/share:/usr/share:/usr/local/share"),
                ),
            ]
            .into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect()
        };
        let argv = args(&["--dir=/w", "--app-id=org.x"]);
        for (user_ld, want) in [
            ("", None),
            ("/opt/a/lib", Some(OsString::from("/opt/a/lib"))),
        ] {
            let command = sibling_command(Path::new("/opt/Chan.AppImage"), &argv, parent(user_ld));
            let env = |key: &str| {
                command
                    .get_envs()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| value.map(OsStr::to_os_string))
            };
            assert_eq!(env("LD_LIBRARY_PATH"), Some(want), "{user_ld:?}");
            assert_eq!(
                env("XDG_DATA_DIRS"),
                Some(Some(OsString::from("/usr/local/share")))
            );
            assert_eq!(env("APPDIR"), Some(None));
            assert_eq!(env("APPIMAGE"), Some(None));
            assert_eq!(env("ARGV0"), Some(None));
        }
        let plain = sibling_command(Path::new("/usr/bin/chan-desktop"), &argv, Vec::new());
        assert_eq!(plain.get_envs().count(), 0);
    }

    /// A started sibling: named `chan-term`, started by a `PATH` that holds
    /// no shell, and no child of this process, whose newest child a cwd
    /// lookup expects to be the window's shell. On Linux also: it leads a
    /// process group of its own and its input is `/dev/null`, so a terminal
    /// this process was started from reaches it with neither its interrupt
    /// keys nor its input. `/bin/sh -c` stands in for the desktop: with no
    /// operand after the script, `$0` is the shell's `argv[0]`, and the
    /// script runs builtins only.
    #[cfg(unix)]
    #[test]
    fn a_started_sibling_is_chan_term_outside_this_process_with_no_shell() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).expect("an empty PATH directory");
        let report = dir.path().join("report");
        let script = r#"stat=
[ -r /proc/self/stat ] && read -r stat < /proc/self/stat
if [ /dev/stdin -ef /dev/null ]; then input=null; else input=other; fi
echo "$0 $PPID $input $stat" > "$REPORT""#;
        let mut command = sibling_command(Path::new("/bin/sh"), &args(&["-c", script]), Vec::new());
        command.env("PATH", &empty).env("REPORT", &report);
        let mut started = command
            .spawn()
            .expect("the sibling starts with no shell on PATH");
        assert!(started.wait().expect("wait for what started").success());
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let line = loop {
            match std::fs::read_to_string(&report) {
                Ok(line) if line.ends_with('\n') => break line,
                _ if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                other => panic!("the sibling wrote no report: {other:?}"),
            }
        };
        let mut fields = line.trim_end().splitn(4, ' ');
        assert_eq!(fields.next(), Some("chan-term"), "argv[0]: {line}");
        let parent: u32 = fields
            .next()
            .and_then(|pid| pid.parse().ok())
            .unwrap_or_else(|| panic!("a parent pid: {line}"));
        assert_ne!(
            parent,
            std::process::id(),
            "no child of this process: {line}"
        );
        #[cfg(target_os = "linux")]
        {
            assert_eq!(fields.next(), Some("null"), "input: {line}");
            // The process group is the third field after the command name.
            let group = |stat: &str| {
                let (_, rest) = stat.rsplit_once(')')?;
                rest.split_whitespace().nth(2).map(str::to_owned)
            };
            let own = std::fs::read_to_string("/proc/self/stat").expect("this process's stat");
            let sibling = fields.next().and_then(group);
            assert!(sibling.is_some(), "a process group: {line}");
            assert_ne!(sibling, group(&own), "a process group of its own: {line}");
        }
    }

    #[test]
    fn preflight_searches_path_for_a_bare_name_and_uses_a_path_as_given() {
        let path = std::env::join_paths([Path::new("/a"), Path::new("/b")]).unwrap();
        // Joined as the preflight joins, so the separator matches on Windows.
        let executables = [
            PathBuf::from("/b").join("btop"),
            PathBuf::from("/w").join("bin/run.sh"),
            PathBuf::from("/opt/tool"),
        ];
        let is_exec = |p: &Path| executables.iter().any(|e| e == p);
        assert_eq!(
            preflight_command(OsStr::new("btop"), Some(&path), Path::new("/w"), is_exec),
            Ok(())
        );
        assert_eq!(
            preflight_command(
                OsStr::new("bin/run.sh"),
                Some(&path),
                Path::new("/w"),
                is_exec
            ),
            Ok(())
        );
        assert_eq!(
            preflight_command(
                OsStr::new("/opt/tool"),
                Some(&path),
                Path::new("/w"),
                is_exec
            ),
            Ok(())
        );
    }

    #[test]
    fn preflight_refuses_a_missing_program() {
        let path = std::env::join_paths([Path::new("/a")]).unwrap();
        let err = preflight_command(OsStr::new("nope"), Some(&path), Path::new("/w"), |_| false)
            .unwrap_err();
        assert!(err.contains("nope") && err.contains("not found"), "{err}");
        let err = preflight_command(
            OsStr::new("./nope.sh"),
            Some(&path),
            Path::new("/w"),
            |_| false,
        )
        .unwrap_err();
        assert!(err.contains("nope.sh"), "{err}");
        let err =
            preflight_command(OsStr::new("nope"), None, Path::new("/w"), |_| true).unwrap_err();
        assert!(err.contains("not found"), "no PATH finds nothing: {err}");
    }

    /// `chan-term` is read before the version probe, so `chan-term
    /// --version` is its own, and its window opens after the GUI-stack
    /// preference, whose AppImage re-exec carries `$ARGV0` and the argv, and
    /// before the GUI's shim install. `$ARGV0` is dropped between the two, so
    /// neither the window's shells nor anything else it starts inherit it.
    #[test]
    fn chan_term_dispatches_around_the_gui_stack_preference_and_before_the_shims() {
        const MAIN_RS: &str = include_str!("main.rs");
        let production = MAIN_RS
            .split("\n#[cfg(test)]\nmod tests {")
            .next()
            .expect("main.rs has a test module");
        let main_start = production.find("\nfn main() {").expect("fn main");
        let main_body = &production[main_start..];
        let order = [
            "let terminal_launch = terminal_mode::launch_if_invoked();",
            "print_version_if_requested()",
            "linux_gui_stack::prefer_system_gui_stack();",
            "std::env::remove_var(\"ARGV0\");",
            "terminal_mode::run(launch);",
            "cs_install::install_bin_shims()",
        ];
        let at: Vec<usize> = order
            .iter()
            .map(|needle| {
                main_body
                    .find(needle)
                    .unwrap_or_else(|| panic!("main runs {needle}"))
            })
            .collect();
        assert!(
            at.windows(2).all(|pair| pair[0] < pair[1]),
            "main runs {order:?} in that order"
        );
    }

    /// Without `--app-id` the window keeps the program name that
    /// `chan-desktop.desktop` names as its `StartupWMClass`, which `argv[0]`
    /// (`chan-term`) would otherwise replace. A source pin: GTK applies the
    /// name, which the desktop guest reading observes.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn a_window_without_an_app_id_keeps_the_desktop_entrys_class() {
        const ENTRY: &str = include_str!("../../../packaging/distros/shared/chan-desktop.desktop");
        let class = format!("StartupWMClass={DESKTOP_PROGRAM_NAME}");
        assert!(ENTRY.lines().any(|line| line == class), "{ENTRY}");
        const SELF: &str = include_str!("terminal_mode.rs");
        let production = SELF
            .split("\n#[cfg(test)]\nmod tests {")
            .next()
            .expect("this file has a test module");
        assert!(production.contains(
            "set_gtk_program_name(launch.app_id.as_deref().unwrap_or(DESKTOP_PROGRAM_NAME));"
        ));
    }

    #[test]
    fn the_terminal_mode_builder_shares_the_app_command_table() {
        const SELF: &str = include_str!("terminal_mode.rs");
        let production = SELF
            .split("\n#[cfg(test)]\nmod tests {")
            .next()
            .expect("this file has a test module");
        assert!(production.contains("crate::app_invoke_handler()"));
        assert!(
            !production.contains("generate_handler!"),
            "one command table, in main.rs"
        );
    }

    #[test]
    fn terminal_exec_claim_serializes_close_paths_and_respects_shutdown_seal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = AppState::with_store(store);

        let first = try_claim_terminal_exec(&state, Uuid::new_v4(), 1, 0, Some("doc-1".into()))
            .expect("first terminal-exec claim succeeds");
        assert!(
            try_claim_terminal_exec(&state, Uuid::new_v4(), 1, 0, Some("doc-1".into())).is_none(),
            "concurrent exit watcher and red-dot close must serialize under one WindowClaim"
        );
        drop(first);

        state.close_preflight.seal_shutdown_admission();
        assert!(
            try_claim_terminal_exec(&state, Uuid::new_v4(), 1, 0, Some("doc-1".into())).is_none(),
            "sealed shutdown admission refuses new terminal-exec claims"
        );
    }
}

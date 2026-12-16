//! Consumer for the desktop window bridge.
//!
//! The embedded chan-server hands each window request to the desktop over an
//! mpsc channel (see `chan_server::DesktopBridge`); this module owns the
//! receiver and turns each [`DesktopWindowOp`] into the matching Tauri action,
//! then completes the op's `oneshot` so the blocked caller unblocks. The
//! requests come from two surfaces: the `cs window new|open|rm|hide|title` CLI,
//! and the launcher's `/api/library/*` HTTP routes (window open/hide, the
//! devserver Connect button, the New-Workspace folder picker).
//!
//! Tauri window operations (build / show / destroy / set_title / dialogs)
//! must run on the main thread, so the handlers hop there via
//! [`on_main`]; the async terminal-open path mirrors the existing
//! `spawn_terminal_window` flow (async-runtime task, build dispatches to
//! main internally). Each op runs in its own task so a blocking folder
//! picker cannot stall unrelated ops.

use std::path::Path;
use std::sync::Arc;

use chan_server::{
    CloseOpPolicy, CloseOutcome, DesktopWindowOp, DiscardPolicy, DiscardWindowOutcome,
    NewWindowKind, WindowOwner,
};
use tauri::AppHandle;
use tokio::sync::{mpsc, oneshot};

use crate::close_preflight::{
    classify_hide_consequence, ActiveTransferKind, ClaimKind, ClosePreflightAction,
    ClosePreflightMode, HideConsequence, TmuxDetachOutcome, NORMAL_DRAIN_MS,
};
use crate::last_window::{self, Gesture};
use crate::preflight_driver::{DesktopActionHost, RemoteCloseTarget};
use crate::{serve, AppState};

/// Drain the window-ops channel until it closes (process exit drops the
/// host that owns the sender). Spawned once from Tauri `.setup()`.
pub async fn run(app: AppHandle, state: Arc<AppState>, mut rx: mpsc::Receiver<DesktopWindowOp>) {
    while let Some(op) = rx.recv().await {
        let app = app.clone();
        let state = Arc::clone(&state);
        tauri::async_runtime::spawn(async move {
            handle(app, state, op).await;
        });
    }
}

async fn handle(app: AppHandle, state: Arc<AppState>, op: DesktopWindowOp) {
    match op {
        DesktopWindowOp::New { kind, focus, reply } => {
            let result = mint_new_window(&state, kind, focus).await;
            if let Some(id) = raise_target_after_mint(focus, &result) {
                let label = serve::resolve_window_label(&app, id);
                crate::raise_new_terminal_window(app, state, label, None);
            }
            let _ = reply.send(result);
        }
        DesktopWindowOp::Open { id, reply } => {
            request_focus_for_open(&state, &id);
            let app2 = app.clone();
            let result = on_main(&app, move || serve::open_window_by_label(&app2, &id))
                .await
                .and_then(|inner| inner);
            let _ = reply.send(result);
        }
        DesktopWindowOp::SetWindowLabel { id, label, reply } => {
            let result = set_remote_window_label(&state, &id, &label).await;
            let _ = reply.send(result);
        }
        DesktopWindowOp::TmuxRequest {
            library_id,
            connection,
            request,
            reply,
        } => {
            let result = request_remote_tmux(&state, &library_id, &connection, request).await;
            let _ = reply.send(result);
        }
        DesktopWindowOp::Hide { id, reply } => {
            hide_window_async(app, state, id, reply).await;
        }
        DesktopWindowOp::Close { id, policy, reply } => {
            close_window(app, state, id, policy, reply).await;
        }
        DesktopWindowOp::ConnectDevserver { id, reply } => {
            // The launcher's Connect button fires this over the bridge; it runs
            // the full devserver connect flow (control terminal, token scrape,
            // dial, window watcher).
            let _ = reply.send(crate::connect_devserver_impl(app, state, id).await);
        }
        // The launcher's connected-devserver row buttons fire these over the
        // desktop bridge. Each reuses the same connection state the connect
        // flow set up; the reply unblocks the route's `dispatch_window_op`.
        DesktopWindowOp::DisconnectDevserver { id, reply } => {
            let result = crate::run_sealed_connection_teardown(
                &app,
                &state,
                crate::SealedTeardownOptions::interactive_devserver(id, false),
            )
            .await
            .map(|_| ());
            let _ = reply.send(result);
        }
        DesktopWindowOp::RemoveDevserver { id, reply } => {
            let result = crate::run_sealed_connection_teardown(
                &app,
                &state,
                crate::SealedTeardownOptions::interactive_devserver(id, true),
            )
            .await;
            let _ = reply.send(result);
        }
        DesktopWindowOp::GrantDevserverNativeTrust { id, reply } => {
            let _ = reply.send(crate::grant_devserver_native_trust(&app, &state, &id).await);
        }
        DesktopWindowOp::RevokeDevserverNativeTrust { id, reply } => {
            let _ = reply.send(crate::revoke_devserver_native_trust(&app, &state, &id).await);
        }
        DesktopWindowOp::ConnectGateway { id, reply } => {
            // The Gateways screen's Connect button: discovery, browser
            // sign-in hand-off when needed, roster fetch, poll spawn.
            let _ = reply.send(crate::gateway::connect_gateway(app, state, id, true).await);
        }
        DesktopWindowOp::GenerateWireguardKey { id, reply } => {
            // The Gateways form's Generate WireGuard key action.
            let _ = reply.send(
                crate::config::generate_wireguard_key(&state.store, &state.gateway_manager, &id)
                    .await,
            );
        }
        DesktopWindowOp::DisconnectGateway { id, reply } => {
            let result = crate::run_sealed_connection_teardown(
                &app,
                &state,
                crate::SealedTeardownOptions::interactive_gateway(id, false),
            )
            .await
            .map(|_| ());
            let _ = reply.send(result);
        }
        DesktopWindowOp::RemoveGateway { id, reply } => {
            let result = crate::run_sealed_connection_teardown(
                &app,
                &state,
                crate::SealedTeardownOptions::interactive_gateway(id, true),
            )
            .await;
            let _ = reply.send(result);
        }
        DesktopWindowOp::OpenDevserverTerminal { id, reply } => {
            let _ = reply.send(crate::open_devserver_terminal_impl(&state, id).await);
        }
        DesktopWindowOp::OpenDevserverWorkspace {
            id,
            path,
            start_terminal,
            reply,
        } => {
            let _ = reply
                .send(crate::open_devserver_workspace_impl(&state, id, path, start_terminal).await);
        }
        DesktopWindowOp::SetDevserverWorkspaceOn {
            id,
            prefix,
            on,
            force,
            reply,
        } => {
            let _ = reply
                .send(crate::set_devserver_workspace_on_impl(&state, id, prefix, on, force).await);
        }
        DesktopWindowOp::ForgetDevserverWorkspace {
            id,
            prefix,
            force,
            reply,
        } => {
            let _ =
                reply.send(crate::forget_devserver_workspace_impl(&state, id, prefix, force).await);
        }
        DesktopWindowOp::PickFolder { reply } => {
            // The launcher's New-Workspace "Browse…" button fires this over the
            // bridge to get a real native folder dialog. The picker is async-
            // callback based and Tauri dialogs must run on the main thread, so the
            // `on_main` hop only SCHEDULES the dialog; the chosen path (or cancel)
            // completes the oneshot from the picker callback. `Ok(None)` = the
            // user cancelled.
            let app2 = app.clone();
            let scheduled = on_main(&app, move || {
                use tauri_plugin_dialog::DialogExt;
                app2.dialog().file().pick_folder(move |chosen| {
                    let path = chosen
                        .and_then(|fp| fp.into_path().ok())
                        .map(|p| p.to_string_lossy().into_owned());
                    let _ = reply.send(Ok(path));
                });
            })
            .await;
            if let Err(e) = scheduled {
                // The reply moved into the picker callback; if SCHEDULING the
                // dialog failed nothing completes it, and the dropped sender maps
                // to an error server-side.
                tracing::warn!(error = %e, "scheduling the folder picker failed");
            }
        }
    }
}

fn raise_target_after_mint(focus: bool, result: &Result<String, String>) -> Option<&str> {
    if focus {
        result.as_ref().ok().map(String::as_str)
    } else {
        None
    }
}

fn request_focus_for_open(state: &AppState, id: &str) {
    if let Some(embedded) = state.embedded() {
        embedded.request_focus(id.strip_prefix("local::").unwrap_or(id));
    }
}

/// Mint either local window kind with the request's native initial-focus choice.
async fn mint_new_window(
    state: &Arc<AppState>,
    kind: NewWindowKind,
    focus: bool,
) -> Result<String, String> {
    match kind {
        NewWindowKind::Terminal => {
            serve::spawn_local_terminal_window_with_focus(Arc::clone(state), focus).await
        }
        NewWindowKind::Workspace { key } => new_workspace_window(state, &key, focus).await,
    }
}

/// `cs window new` (workspace tenant): open another window of the
/// workspace rooted at `key` by minting a window into the library registry
/// (the watcher opens it). Errors when no workspace runtime of the embedded
/// host goes by `key`. The host is asked rather than the desktop's own map
/// of what it mounted, since the launcher's on and off mount and unmount
/// through the host alone; it answers from the keys it stores, and `key`,
/// the root the workspace's registry row stores as its control socket sends
/// it, is one of them, so nothing is resolved. Returns the new window's id
/// as the registry stores it: the id `cs window list` shows and `--window`
/// takes, not the native label the desktop names its view by.
async fn new_workspace_window(
    state: &Arc<AppState>,
    key: &str,
    focus: bool,
) -> Result<String, String> {
    let embedded = state
        .embedded()
        .ok_or_else(|| "embedded local server is unavailable".to_string())?;
    if !embedded.is_workspace_mounted_by_key(Path::new(key)) {
        return Err(format!("workspace {key} is not running"));
    }
    let record = embedded.mint_workspace_window_with_focus(Path::new(key), focus)?;
    Ok(record.window_id)
}

/// `cs window hide` / the launcher window hide: classify the hide gesture's
/// real native consequence before touching watcher or bury state, run
/// edit-aware preflight when hiding tears down the webview (or detaches the
/// last tmux window), and check caller cancellation right into the final
/// main-thread commit closure.
pub(crate) async fn hide_window_async<D: DesktopActionHost>(
    app: D,
    state: Arc<AppState>,
    id: String,
    mut reply: oneshot::Sender<Result<(), String>>,
) {
    if reply.is_closed() {
        return;
    }

    // Re-evaluate up to 3 times if remote active-transfer status flips while a
    // dialog is open.
    for _ in 0..3 {
        if reply.is_closed() {
            return;
        }
        let app_probe = app.clone();
        let state_probe = Arc::clone(&state);
        let id_probe = id.clone();
        let probe = match app
            .on_main(move || {
                let label = app_probe.resolve_window_label(&id_probe);
                let probed = app_probe.probe_window(&label)?;
                let has_live_watcher = serve::has_live_watcher_view_for_lib(&state_probe, &label);
                let has_remote_transfer =
                    has_live_watcher && state_probe.devserver_window_has_active_transfer(&label);
                let last_tmux = app_probe.last_shown_tmux_connection(&state_probe, &label);
                Some((
                    label,
                    probed.title,
                    has_live_watcher,
                    has_remote_transfer,
                    last_tmux,
                ))
            })
            .await
        {
            Ok(Some(probe)) => probe,
            Ok(None) => {
                // Already-gone native window is an idempotent no-op.
                let _ = reply.send(Ok(()));
                return;
            }
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };

        let (label, title, has_live_watcher, has_remote_transfer, last_tmux) = probe;
        let consequence = classify_hide_consequence(
            &label,
            has_live_watcher,
            has_remote_transfer,
            last_tmux.is_some(),
        );

        match consequence {
            HideConsequence::NoOpKeptOpen => {
                // Missing watcher view on a `lib-*` window makes burying a
                // no-op; return early before `bury_window_now` so no pending
                // hide is queued and no freeze or discard runs.
                let _ = reply.send(Ok(()));
                return;
            }
            HideConsequence::LiveInPlace => {
                if label.starts_with("control-terminal-") {
                    let app_commit = app.clone();
                    let state_commit = Arc::clone(&state);
                    let label_commit = label.clone();
                    let committed = match app
                        .on_main(move || {
                            if reply.is_closed() {
                                return (reply, None);
                            }
                            let res = app_commit
                                .hide_control_terminal_in_place(&state_commit, &label_commit)
                                .map_err(|err| {
                                    tracing::debug!(label = %label_commit, %err, "control-terminal hide refused");
                                    err
                                });
                            (reply, Some(res))
                        })
                        .await
                    {
                        Ok((r, res)) => {
                            reply = r;
                            res
                        }
                        Err(_) => return,
                    };
                    if let Some(res) = committed {
                        let _ = reply.send(res);
                    }
                    return;
                }

                // Remote active-transfer window: ask "Hide" / "Keep open" and
                // recheck transfer status at admission before hiding in place.
                let message = format!(
                    "\"{title}\" has a file transfer in progress. Keep the window open to \
                     watch it finish, or hide it; the transfer keeps running in the \
                     background (cancel it from the transfer bar if you need to)."
                );
                let chose_hide = tokio::select! {
                    _ = reply.closed() => return,
                    ans = app.prompt_confirm("Transfer in progress", &message, "Hide", "Keep open") => ans,
                };
                if !chose_hide {
                    let _ = reply.send(Err("cancelled".to_string()));
                    return;
                }

                enum TransferCommit {
                    Done(Result<(), String>),
                    TransferEndedRerun,
                    CallerClosed,
                }
                let app_commit = app.clone();
                let state_commit = Arc::clone(&state);
                let label_commit = label.clone();
                let commit_step = match app
                    .on_main(move || {
                        if reply.is_closed() {
                            return (reply, TransferCommit::CallerClosed);
                        }
                        let live_watcher =
                            serve::has_live_watcher_view_for_lib(&state_commit, &label_commit);
                        if !live_watcher {
                            return (reply, TransferCommit::Done(Ok(())));
                        }
                        if !state_commit.devserver_window_has_active_transfer(&label_commit) {
                            // Transfer ended while the prompt was open; hiding now
                            // tears down the webview, so re-run destructive preflight.
                            return (reply, TransferCommit::TransferEndedRerun);
                        }
                        let _reservation = match app_commit.last_window_reserve(
                            &state_commit,
                            &label_commit,
                            Gesture::Hide,
                        ) {
                            Ok((_, res)) => res,
                            Err(err) => return (reply, TransferCommit::Done(Err(err))),
                        };
                        app_commit.hide_window_in_place(&state_commit, &label_commit);
                        (reply, TransferCommit::Done(Ok(())))
                    })
                    .await
                {
                    Ok((r, step)) => {
                        reply = r;
                        step
                    }
                    Err(_) => return,
                };
                match commit_step {
                    TransferCommit::CallerClosed => return,
                    TransferCommit::Done(res) => {
                        let _ = reply.send(res);
                        return;
                    }
                    TransferCommit::TransferEndedRerun => continue,
                }
            }
            HideConsequence::DestructiveTeardown => {
                if let Some((library_id, connection)) = last_tmux {
                    let result = tokio::select! {
                        _ = reply.closed() => return,
                        res = crate::detach_tmux_connection(&app, &state, &library_id, &connection, None) => {
                            match res {
                                Ok(TmuxDetachOutcome::Detached) => Ok(()),
                                Ok(TmuxDetachOutcome::Cancelled) => Err("cancelled".to_string()),
                                Err(err) => Err(err),
                            }
                        }
                    };
                    if !reply.is_closed() {
                        let _ = reply.send(result);
                    }
                    return;
                }

                let claim =
                    match crate::try_claim_single_window(&state, &label, ClaimKind::SingleHide) {
                        Ok(claim) => claim,
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            return;
                        }
                    };
                let preflight = tokio::select! {
                    _ = reply.closed() => {
                        drop(claim);
                        return;
                    }
                    res = crate::run_single_window_preflight(
                        &app,
                        &state,
                        &label,
                        ClosePreflightAction::Hide,
                        ClosePreflightMode::Interactive,
                        NORMAL_DRAIN_MS,
                        crate::active_transfer_kind_for_window(&state, &label),
                        "Hide without these edits",
                        claim.op_id(),
                    ) => res,
                };
                let outcome = match preflight {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        drop(claim);
                        if !reply.is_closed() {
                            let _ = reply.send(Err(err));
                        }
                        return;
                    }
                };

                if reply.is_closed() {
                    if let Some(prepared) = outcome.prepared.as_ref() {
                        crate::dispatch_resume_and_restore_on_main(
                            &app,
                            std::slice::from_ref(prepared),
                        )
                        .await;
                    }
                    drop(claim);
                    return;
                }

                // Recheck remote active transfer before committing: if a transfer
                // started while the preflight prompt was open, restore the page
                // and route to the live-in-place transfer prompt.
                let transfer_started = label.starts_with("lib-")
                    && serve::has_live_watcher_view_for_lib(&state, &label)
                    && state.devserver_window_has_active_transfer(&label);
                if transfer_started {
                    if let Some(prepared) = outcome.prepared.as_ref() {
                        crate::dispatch_resume_and_restore_on_main(
                            &app,
                            std::slice::from_ref(prepared),
                        )
                        .await;
                    }
                    drop(claim);
                    continue;
                }

                let app_commit = app.clone();
                let state_commit = Arc::clone(&state);
                let label_commit = label.clone();
                let op_id = claim.op_id();
                let expected_claimed = outcome.expected_claimed.clone();
                let prepared_for_commit = outcome.prepared.clone();
                let keep_promised = outcome.keep_promised;
                let backstop_deadline = outcome.backstop_commit_deadline;

                enum HideCommitStep {
                    CallerClosed,
                    Aborted(Result<(), String>),
                    CommittedGraceful {
                        barrier: crate::close_preflight::DestroyBarrierRegistration,
                        reservation: last_window::CloseReservation,
                    },
                    CommittedImmediate,
                }

                let commit_step = match app
                    .on_main(move || {
                        if reply.is_closed() {
                            if let Some(p) = prepared_for_commit.as_ref() {
                                crate::dispatch_resume_and_restore_host(
                                    &app_commit,
                                    std::slice::from_ref(p),
                                );
                            }
                            return (reply, HideCommitStep::CallerClosed);
                        }
                        let live_watcher =
                            serve::has_live_watcher_view_for_lib(&state_commit, &label_commit);
                        if !live_watcher {
                            if let Some(p) = prepared_for_commit.as_ref() {
                                crate::dispatch_resume_and_restore_host(
                                    &app_commit,
                                    std::slice::from_ref(p),
                                );
                            }
                            return (reply, HideCommitStep::Aborted(Ok(())));
                        }
                        if let Some(p) = prepared_for_commit.as_ref() {
                            let gate = crate::close_preflight::verify_commit_gate(
                                std::slice::from_ref(p),
                                false,
                                None,
                                backstop_deadline,
                                std::time::Instant::now(),
                            );
                            let claim_ok = state_commit
                                .close_preflight
                                .claims
                                .verify_claims(op_id, &expected_claimed);
                            if gate.is_err() || claim_ok.is_err() {
                                crate::dispatch_resume_and_restore_host(
                                    &app_commit,
                                    std::slice::from_ref(p),
                                );
                                return (
                                    reply,
                                    HideCommitStep::Aborted(Err(
                                        "window changed during hide preflight".to_string(),
                                    )),
                                );
                            }
                        }
                        let mut reservation = match app_commit.last_window_reserve(
                            &state_commit,
                            &label_commit,
                            Gesture::Hide,
                        ) {
                            Ok((_, res)) => res,
                            Err(err) => {
                                if let Some(p) = prepared_for_commit.as_ref() {
                                    crate::dispatch_resume_and_restore_host(
                                        &app_commit,
                                        std::slice::from_ref(p),
                                    );
                                }
                                return (reply, HideCommitStep::Aborted(Err(err)));
                            }
                        };
                        if let Some(p) = prepared_for_commit.as_ref() {
                            crate::emit_commit_point_on_main(&app_commit, std::slice::from_ref(p));
                        }
                        if keep_promised {
                            state_commit.close_preflight.webview2.note_keep_promised();
                            let barrier = state_commit
                                .close_preflight
                                .destroy_barriers
                                .register(vec![label_commit.clone()]);
                            app_commit.bury_window_now(&state_commit, &label_commit);
                            if app_commit.probe_window(&label_commit).is_some() {
                                state_commit
                                    .close_preflight
                                    .mark_unprevented_close(&label_commit);
                                if app_commit.close_window_graceful(&label_commit).is_err() {
                                    state_commit
                                        .close_preflight
                                        .take_unprevented_close(&label_commit);
                                }
                            } else {
                                barrier.barrier().mark_destroyed(&label_commit);
                            }
                            reservation.commit_awaiting_destroy();
                            (
                                reply,
                                HideCommitStep::CommittedGraceful {
                                    barrier,
                                    reservation,
                                },
                            )
                        } else {
                            app_commit.bury_window_now(&state_commit, &label_commit);
                            reservation.commit_awaiting_destroy();
                            (reply, HideCommitStep::CommittedImmediate)
                        }
                    })
                    .await
                {
                    Ok((r, step)) => {
                        reply = r;
                        step
                    }
                    Err(err) => {
                        if let Some(p) = outcome.prepared.as_ref() {
                            crate::dispatch_resume_and_restore_on_main(
                                &app,
                                std::slice::from_ref(p),
                            )
                            .await;
                        }
                        drop(claim);
                        tracing::warn!(%err, "scheduling hide commit failed");
                        return;
                    }
                };

                match commit_step {
                    HideCommitStep::CallerClosed => {
                        drop(claim);
                        return;
                    }
                    HideCommitStep::Aborted(res) => {
                        drop(claim);
                        let _ = reply.send(res);
                        return;
                    }
                    HideCommitStep::CommittedImmediate => {
                        drop(claim);
                        let _ = reply.send(Ok(()));
                        return;
                    }
                    HideCommitStep::CommittedGraceful {
                        barrier,
                        reservation,
                    } => {
                        crate::await_destroy_barrier_with_fallback(
                            &app,
                            &barrier,
                            std::slice::from_ref(&label),
                        )
                        .await;
                        drop(reservation);
                        drop(claim);
                        let _ = reply.send(Ok(()));
                        return;
                    }
                }
            }
        }
    }
    let _ = reply.send(Err("hide preflight could not settle".to_string()));
}

/// Truly destroy a window after applying last-window admission, target
/// resolution, policy-driven close preflight, and caller cancellation checks.
pub(crate) async fn close_window<D: DesktopActionHost>(
    app: D,
    state: Arc<AppState>,
    id: String,
    policy: CloseOpPolicy,
    mut reply: oneshot::Sender<Result<CloseOutcome, String>>,
) {
    // Point 1: caller cancellation check at entry.
    if reply.is_closed() {
        return;
    }

    // Refuse malformed/mismatched composite ids and resolve authoritative owner.
    let resolved = match state
        .embedded()
        .map(|embedded| embedded.resolve_window_target(&id))
    {
        Some(Ok(target)) => target,
        Some(Err(error)) => {
            let _ = reply.send(Err(error.to_string()));
            return;
        }
        None => None,
    };
    let resolved_was_some = resolved.is_some();

    // Refuse unmanaged desktop windows (about, main, terminal-exec).
    if resolved.is_none()
        && matches!(
            id.as_str(),
            "about" | "main" | crate::terminal_mode::WINDOW_LABEL
        )
    {
        let _ = reply.send(Ok(CloseOutcome::NotFound));
        return;
    }

    if let Err(refusal) = close_refusal_host(&app, &state, &id) {
        let _ = reply.send(Err(refusal));
        return;
    }

    let target = match resolved {
        Some(target) => target,
        None => {
            if let Some(ds_id) = id.strip_prefix("control-terminal-") {
                let exists = app.probe_window(&id).is_some();
                if exists {
                    chan_server::ResolvedWindowTarget {
                        owner: WindowOwner::ControlTerminal(ds_id.to_string()),
                        bare_id: id.clone(),
                        label: id.clone(),
                    }
                } else {
                    let _ = reply.send(Ok(CloseOutcome::NotFound));
                    return;
                }
            } else if policy == CloseOpPolicy::ForceDrainOnly {
                let label = app.resolve_window_label(&id);
                if serve::is_workspace_webview_label(&label) && app.probe_window(&label).is_some() {
                    let (owner, bare_id) = if let Some(bare) = label.strip_prefix("local::") {
                        (WindowOwner::Local, bare.to_string())
                    } else if let Some((lib, bare)) = label.split_once("::") {
                        (WindowOwner::Devserver(lib.to_string()), bare.to_string())
                    } else {
                        let _ = reply.send(Ok(CloseOutcome::NotFound));
                        return;
                    };
                    chan_server::ResolvedWindowTarget {
                        owner,
                        bare_id,
                        label,
                    }
                } else {
                    let _ = reply.send(Ok(CloseOutcome::NotFound));
                    return;
                }
            } else {
                let _ = reply.send(Ok(CloseOutcome::NotFound));
                return;
            }
        }
    };

    if let WindowOwner::ControlTerminal(devserver_id) = target.owner {
        let captured_run = state
            .control_terminal_runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&devserver_id)
            .cloned();
        let expected_generation = captured_run.as_ref().map(|r| r.generation);
        let expected_tenant = captured_run
            .as_ref()
            .map_or(chan_server::ExpectedControlTenant::Absent, |r| {
                chan_server::ExpectedControlTenant::Exact(r.prefix.clone())
            });
        let discard_policy = match policy {
            CloseOpPolicy::InteractiveCheckTerminals => DiscardPolicy::RequireNoLiveTerminals,
            CloseOpPolicy::InteractiveAllowTerminals | CloseOpPolicy::ForceDrainOnly => {
                DiscardPolicy::AllowLiveTerminals
            }
        };
        let reap_guard = crate::ControlTerminalReapGuard {
            label: target.label.clone(),
            expected_generation,
            expected_tenant,
            policy: discard_policy,
        };
        let is_connected_or_connecting = state.devservers.is_connected(&devserver_id)
            || state
                .devserver_connecting
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&devserver_id);
        if is_connected_or_connecting {
            let mut options = if policy == CloseOpPolicy::ForceDrainOnly {
                crate::SealedTeardownOptions::force_drain_devserver(devserver_id.clone(), false)
            } else {
                crate::SealedTeardownOptions::interactive_devserver(devserver_id.clone(), false)
            };
            options.control_reap = Some(reap_guard);
            let result = tokio::select! {
                _ = reply.closed() => return,
                res = crate::run_sealed_connection_teardown(&app, &state, options) => res,
            };
            match result {
                Ok(_) => {
                    if !reply.is_closed() {
                        let _ = reply.send(Ok(CloseOutcome::Closed));
                    }
                }
                Err(err) => {
                    if !reply.is_closed() {
                        let _ = reply.send(Err(err));
                    }
                }
            }
            return;
        }

        // Disconnected or dead control terminal: run single-window preflight
        // (bypasses when unregistered), keep the claim held through teardown,
        // seal the devserver entity, and atomically reap only the captured
        // control tenant before closing the native surface.
        let mode = match policy {
            CloseOpPolicy::ForceDrainOnly => ClosePreflightMode::DrainOnly,
            CloseOpPolicy::InteractiveCheckTerminals | CloseOpPolicy::InteractiveAllowTerminals => {
                ClosePreflightMode::Interactive
            }
        };
        if policy == CloseOpPolicy::ForceDrainOnly {
            state.close_preflight.webview2.note_keep_promised();
        }
        let mut claim_guard = None;
        let mut preflight_outcome = None;
        if app.probe_window(&target.label).is_some() {
            let claim =
                match crate::try_claim_single_window(&state, &target.label, ClaimKind::SingleClose)
                {
                    Ok(claim) => claim,
                    Err(err) => {
                        let _ = reply.send(Err(err));
                        return;
                    }
                };
            let preflight = tokio::select! {
                _ = reply.closed() => {
                    drop(claim);
                    return;
                }
                res = crate::run_single_window_preflight(
                    &app,
                    &state,
                    &target.label,
                    ClosePreflightAction::Close,
                    mode,
                    NORMAL_DRAIN_MS,
                    ActiveTransferKind::None,
                    "Close without these edits",
                    claim.op_id(),
                ) => res,
            };
            match preflight {
                Ok(outcome) => {
                    claim_guard = Some(claim);
                    preflight_outcome = Some(outcome);
                }
                Err(err) => {
                    drop(claim);
                    if !reply.is_closed() {
                        let _ = reply.send(Err(err));
                    }
                    return;
                }
            }
        }

        if reply.is_closed() {
            if let Some(p) = preflight_outcome.as_ref().and_then(|o| o.prepared.as_ref()) {
                crate::dispatch_resume_and_restore_on_main(&app, std::slice::from_ref(p)).await;
            }
            drop(claim_guard);
            return;
        }

        let state_wake = Arc::clone(&state);
        let ds_wake = vec![devserver_id.clone()];
        let mut seal_guard = state
            .close_preflight
            .connection_admission
            .seal_entities(vec![devserver_id.clone()], Vec::new())
            .with_on_unseal(move || {
                crate::wake_watcher_views_for_devservers(&state_wake, &ds_wake)
            });
        crate::cancel_devserver_retargets(&state, &devserver_id);

        enum ControlMainGate {
            CallerClosed,
            Aborted(String),
            Reserved {
                reservation: Option<last_window::CloseReservation>,
                barrier: Option<crate::close_preflight::DestroyBarrierRegistration>,
            },
        }

        let app_gate = app.clone();
        let state_gate = Arc::clone(&state);
        let label_gate = target.label.clone();
        let ds_gate = devserver_id.clone();
        let guard_gate = reap_guard.clone();
        let op_id = claim_guard.as_ref().map(|c| c.op_id());
        let expected_claimed = preflight_outcome
            .as_ref()
            .map(|o| o.expected_claimed.clone())
            .unwrap_or_default();
        let prepared_for_gate = preflight_outcome.as_ref().and_then(|o| o.prepared.clone());
        let backstop_deadline = preflight_outcome
            .as_ref()
            .and_then(|o| o.backstop_commit_deadline);
        let keep_promised = preflight_outcome.as_ref().is_some_and(|o| o.keep_promised)
            || policy == CloseOpPolicy::ForceDrainOnly;

        let gate_step = match app
            .on_main(move || {
                if reply.is_closed() {
                    if let Some(p) = prepared_for_gate.as_ref() {
                        crate::dispatch_resume_and_restore_host(&app_gate, std::slice::from_ref(p));
                    }
                    return (reply, ControlMainGate::CallerClosed);
                }
                if let (Some(p), Some(op_id)) = (prepared_for_gate.as_ref(), op_id) {
                    let gate_ok = crate::close_preflight::verify_commit_gate(
                        std::slice::from_ref(p),
                        false,
                        None,
                        backstop_deadline,
                        std::time::Instant::now(),
                    );
                    let claim_ok = state_gate
                        .close_preflight
                        .claims
                        .verify_claims(op_id, &expected_claimed);
                    if gate_ok.is_err() || claim_ok.is_err() {
                        crate::dispatch_resume_and_restore_host(&app_gate, std::slice::from_ref(p));
                        return (
                            reply,
                            ControlMainGate::Aborted(
                                "window changed during close preflight".to_string(),
                            ),
                        );
                    }
                }
                let still_disconnected = !state_gate.devservers.is_connected(&ds_gate)
                    && !state_gate
                        .devserver_connecting
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .contains(&ds_gate);
                if !still_disconnected
                    || !crate::control_run_matches(&state_gate, &ds_gate, &guard_gate)
                {
                    if let Some(p) = prepared_for_gate.as_ref() {
                        crate::dispatch_resume_and_restore_host(&app_gate, std::slice::from_ref(p));
                    }
                    return (
                        reply,
                        ControlMainGate::Aborted(
                            "control terminal changed during close".to_string(),
                        ),
                    );
                }
                let reservation = if app_gate.probe_window(&label_gate).is_some() {
                    match app_gate.last_window_reserve(&state_gate, &label_gate, Gesture::Close) {
                        Ok((_, res)) => Some(res),
                        Err(err) => {
                            if let Some(p) = prepared_for_gate.as_ref() {
                                crate::dispatch_resume_and_restore_host(
                                    &app_gate,
                                    std::slice::from_ref(p),
                                );
                            }
                            return (reply, ControlMainGate::Aborted(err));
                        }
                    }
                } else {
                    None
                };
                if keep_promised {
                    state_gate.close_preflight.webview2.note_keep_promised();
                }
                let barrier = if app_gate.probe_window(&label_gate).is_some() {
                    Some(
                        state_gate
                            .close_preflight
                            .destroy_barriers
                            .register(vec![label_gate.clone()]),
                    )
                } else {
                    None
                };
                (
                    reply,
                    ControlMainGate::Reserved {
                        reservation,
                        barrier,
                    },
                )
            })
            .await
        {
            Ok((r, step)) => {
                reply = r;
                step
            }
            Err(err) => {
                if let Some(p) = preflight_outcome.as_ref().and_then(|o| o.prepared.as_ref()) {
                    crate::dispatch_resume_and_restore_on_main(&app, std::slice::from_ref(p)).await;
                }
                drop(seal_guard);
                drop(claim_guard);
                tracing::warn!(%err, "scheduling control-terminal close gate failed");
                return;
            }
        };

        let (mut reservation, barrier) = match gate_step {
            ControlMainGate::CallerClosed => {
                drop(seal_guard);
                drop(claim_guard);
                return;
            }
            ControlMainGate::Aborted(err) => {
                drop(seal_guard);
                drop(claim_guard);
                let _ = reply.send(Err(err));
                return;
            }
            ControlMainGate::Reserved {
                reservation,
                barrier,
            } => (reservation, barrier),
        };

        if let Err(err) = crate::reap_control_window_guarded(&state, &reap_guard).await {
            if let Some(p) = preflight_outcome.as_ref().and_then(|o| o.prepared.as_ref()) {
                crate::dispatch_resume_and_restore_on_main(&app, std::slice::from_ref(p)).await;
            }
            drop(reservation);
            drop(seal_guard);
            drop(claim_guard);
            let _ = reply.send(Err(err));
            return;
        }

        seal_guard.suppress_unseal_callback();
        let app_close = app.clone();
        let state_close = Arc::clone(&state);
        let label_close = target.label.clone();
        let prepared_close = preflight_outcome.as_ref().and_then(|o| o.prepared.clone());
        let closed_native = app
            .on_main(move || {
                if let Some(p) = prepared_close.as_ref() {
                    crate::emit_commit_point_on_main(&app_close, std::slice::from_ref(p));
                }
                if app_close.probe_window(&label_close).is_some() {
                    if keep_promised {
                        state_close
                            .close_preflight
                            .mark_unprevented_close(&label_close);
                        if app_close.close_window_graceful(&label_close).is_err() {
                            state_close
                                .close_preflight
                                .take_unprevented_close(&label_close);
                            app_close.destroy_window(&label_close).map(|()| true)
                        } else {
                            Ok(true)
                        }
                    } else {
                        app_close.destroy_window(&label_close).map(|()| true)
                    }
                } else {
                    Ok(false)
                }
            })
            .await
            .and_then(|inner| inner);

        if matches!(closed_native, Ok(true)) {
            if let Some(res) = reservation.as_mut() {
                res.commit_awaiting_destroy();
            }
            if let Some(barrier) = barrier.as_ref() {
                if keep_promised {
                    crate::await_destroy_barrier_with_fallback(
                        &app,
                        barrier,
                        std::slice::from_ref(&target.label),
                    )
                    .await;
                }
            }
        }
        crate::close_devserver_control_terminal_guarded(&app, &state, &devserver_id, &reap_guard)
            .await;
        drop(reservation);
        drop(seal_guard);
        drop(claim_guard);
        if !reply.is_closed() {
            let _ = reply.send(closed_native.map(|_| CloseOutcome::Closed));
        }
        return;
    }

    let remote_target: Option<RemoteCloseTarget> = match &target.owner {
        WindowOwner::Devserver(library_id) => {
            match crate::capture_remote_close_target(&state, library_id, &target.bare_id) {
                Some(captured) => Some(captured),
                None => {
                    if resolved_was_some {
                        let _ = reply.send(Err(
                            "window owner or connection changed during close".to_string()
                        ));
                    } else {
                        let _ = reply.send(Ok(CloseOutcome::NotFound));
                    }
                    return;
                }
            }
        }
        WindowOwner::Local => None,
        WindowOwner::ControlTerminal(_) => unreachable!("handled above"),
    };

    let label = target.label.clone();
    let bare_id = target.bare_id.clone();
    let mode = match policy {
        CloseOpPolicy::ForceDrainOnly => ClosePreflightMode::DrainOnly,
        CloseOpPolicy::InteractiveCheckTerminals | CloseOpPolicy::InteractiveAllowTerminals => {
            ClosePreflightMode::Interactive
        }
    };
    if policy == CloseOpPolicy::ForceDrainOnly {
        state.close_preflight.webview2.note_keep_promised();
    }

    let live_exists = app.probe_window(&label).is_some();
    let mut claim_guard = None;
    let mut preflight_outcome = None;

    if live_exists {
        let claim = match crate::try_claim_single_window(&state, &label, ClaimKind::SingleClose) {
            Ok(claim) => claim,
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };
        // Point 2: caller cancellation via `tokio::select!` during preflight.
        let preflight = tokio::select! {
            _ = reply.closed() => {
                drop(claim);
                return;
            }
            res = crate::run_single_window_preflight(
                &app,
                &state,
                &label,
                ClosePreflightAction::Close,
                mode,
                NORMAL_DRAIN_MS,
                crate::active_transfer_kind_for_window(&state, &label),
                "Close without these edits",
                claim.op_id(),
            ) => res,
        };
        match preflight {
            Ok(outcome) => {
                claim_guard = Some(claim);
                preflight_outcome = Some(outcome);
            }
            Err(err) => {
                drop(claim);
                if !reply.is_closed() {
                    let _ = reply.send(Err(err));
                }
                return;
            }
        }
    }

    // Point 3: caller cancellation check right before scheduling `on_main`.
    if reply.is_closed() {
        if let Some(p) = preflight_outcome.as_ref().and_then(|o| o.prepared.as_ref()) {
            crate::dispatch_resume_and_restore_on_main(&app, std::slice::from_ref(p)).await;
        }
        drop(claim_guard);
        return;
    }

    // Point 4: atomic main-thread reservation and gate check (including
    // `reply.is_closed()` INSIDE the queued main-thread closure).
    enum CloseMainGate {
        CallerClosed,
        Aborted(String),
        Reserved {
            reservation: Option<last_window::CloseReservation>,
            barrier: Option<crate::close_preflight::DestroyBarrierRegistration>,
        },
    }

    let app_gate = app.clone();
    let state_gate = Arc::clone(&state);
    let label_gate = label.clone();
    let op_id = claim_guard.as_ref().map(|c| c.op_id());
    let expected_claimed = preflight_outcome
        .as_ref()
        .map(|o| o.expected_claimed.clone())
        .unwrap_or_default();
    let prepared_for_gate = preflight_outcome.as_ref().and_then(|o| o.prepared.clone());
    let backstop_deadline = preflight_outcome
        .as_ref()
        .and_then(|o| o.backstop_commit_deadline);
    let keep_promised = preflight_outcome.as_ref().is_some_and(|o| o.keep_promised)
        || policy == CloseOpPolicy::ForceDrainOnly;

    let gate_step = match app
        .on_main(move || {
            if reply.is_closed() {
                if let Some(p) = prepared_for_gate.as_ref() {
                    crate::dispatch_resume_and_restore_host(&app_gate, std::slice::from_ref(p));
                }
                return (reply, CloseMainGate::CallerClosed);
            }
            if let (Some(p), Some(op_id)) = (prepared_for_gate.as_ref(), op_id) {
                let gate_ok = crate::close_preflight::verify_commit_gate(
                    std::slice::from_ref(p),
                    false,
                    None,
                    backstop_deadline,
                    std::time::Instant::now(),
                );
                let claim_ok = state_gate
                    .close_preflight
                    .claims
                    .verify_claims(op_id, &expected_claimed);
                if gate_ok.is_err() || claim_ok.is_err() {
                    crate::dispatch_resume_and_restore_host(&app_gate, std::slice::from_ref(p));
                    return (
                        reply,
                        CloseMainGate::Aborted("window changed during close preflight".to_string()),
                    );
                }
            }
            let reservation = if app_gate.probe_window(&label_gate).is_some() {
                match app_gate.last_window_reserve(&state_gate, &label_gate, Gesture::Close) {
                    Ok((_, res)) => Some(res),
                    Err(err) => {
                        if let Some(p) = prepared_for_gate.as_ref() {
                            crate::dispatch_resume_and_restore_host(
                                &app_gate,
                                std::slice::from_ref(p),
                            );
                        }
                        return (reply, CloseMainGate::Aborted(err));
                    }
                }
            } else {
                None
            };
            if keep_promised {
                state_gate.close_preflight.webview2.note_keep_promised();
            }
            let barrier = if app_gate.probe_window(&label_gate).is_some() {
                Some(
                    state_gate
                        .close_preflight
                        .destroy_barriers
                        .register(vec![label_gate.clone()]),
                )
            } else {
                None
            };
            (
                reply,
                CloseMainGate::Reserved {
                    reservation,
                    barrier,
                },
            )
        })
        .await
    {
        Ok((r, step)) => {
            reply = r;
            step
        }
        Err(err) => {
            if let Some(p) = preflight_outcome.as_ref().and_then(|o| o.prepared.as_ref()) {
                crate::dispatch_resume_and_restore_on_main(&app, std::slice::from_ref(p)).await;
            }
            drop(claim_guard);
            tracing::warn!(%err, "scheduling close gate failed");
            return;
        }
    };

    let (mut reservation, barrier) = match gate_step {
        CloseMainGate::CallerClosed => {
            drop(claim_guard);
            return;
        }
        CloseMainGate::Aborted(err) => {
            drop(claim_guard);
            let _ = reply.send(Err(err));
            return;
        }
        CloseMainGate::Reserved {
            reservation,
            barrier,
        } => (reservation, barrier),
    };

    // Execute authoritative discard according to owner and policy.
    let author_outcome: Result<CloseOutcome, String> = match target.owner {
        WindowOwner::Local => {
            let discard_policy = match policy {
                CloseOpPolicy::InteractiveCheckTerminals => DiscardPolicy::RequireNoLiveTerminals,
                CloseOpPolicy::InteractiveAllowTerminals | CloseOpPolicy::ForceDrainOnly => {
                    DiscardPolicy::AllowLiveTerminals
                }
            };
            match state
                .embedded()
                .ok_or_else(|| "embedded local server is unavailable".to_string())
                .and_then(|embedded| embedded.discard_window_with_policy(&bare_id, discard_policy))
            {
                Ok(DiscardWindowOutcome::Discarded) => Ok(CloseOutcome::Removed),
                Ok(DiscardWindowOutcome::NotFound) => Ok(CloseOutcome::NotFound),
                Ok(DiscardWindowOutcome::HasLiveTerminals(n)) => Err(format!(
                    "window {bare_id} has {n} live terminal session(s); re-run with --force to remove them"
                )),
                Err(err) => Err(err),
            }
        }
        WindowOwner::Devserver(_) => {
            let remote = remote_target
                .as_ref()
                .expect("remote close target captured before preflight");
            app.discard_remote_window(&state, remote, policy).await
        }
        WindowOwner::ControlTerminal(_) => unreachable!("handled above"),
    };

    let authoritative = match author_outcome {
        Ok(outcome) => outcome,
        Err(err) => {
            if let Some(p) = preflight_outcome.as_ref().and_then(|o| o.prepared.as_ref()) {
                crate::dispatch_resume_and_restore_on_main(&app, std::slice::from_ref(p)).await;
            }
            drop(reservation);
            drop(claim_guard);
            let _ = reply.send(Err(err));
            return;
        }
    };

    // Authoritative discard succeeded: close native surface.
    let app_close = app.clone();
    let state_close = Arc::clone(&state);
    let label_close = label.clone();
    let prepared_close = preflight_outcome.as_ref().and_then(|o| o.prepared.clone());
    let closed_native = app
        .on_main(move || {
            if let Some(p) = prepared_close.as_ref() {
                crate::emit_commit_point_on_main(&app_close, std::slice::from_ref(p));
            }
            if app_close.probe_window(&label_close).is_some() {
                if keep_promised {
                    state_close
                        .close_preflight
                        .mark_unprevented_close(&label_close);
                    if app_close.close_window_graceful(&label_close).is_err() {
                        state_close
                            .close_preflight
                            .take_unprevented_close(&label_close);
                        app_close.destroy_window(&label_close).map(|()| true)
                    } else {
                        Ok(true)
                    }
                } else {
                    app_close.destroy_window(&label_close).map(|()| true)
                }
            } else {
                Ok(false)
            }
        })
        .await
        .and_then(|inner| inner);

    if matches!(closed_native, Ok(true)) {
        if let Some(res) = reservation.as_mut() {
            res.commit_awaiting_destroy();
        }
        if let Some(barrier) = barrier.as_ref() {
            if keep_promised {
                crate::await_destroy_barrier_with_fallback(
                    &app,
                    barrier,
                    std::slice::from_ref(&label),
                )
                .await;
            }
        }
    }
    drop(reservation);
    drop(claim_guard);

    let is_local_owner = matches!(target.owner, WindowOwner::Local);
    let final_result = closed_native.map(|destroyed| match authoritative {
        CloseOutcome::Removed => CloseOutcome::Removed,
        CloseOutcome::Closed => CloseOutcome::Closed,
        CloseOutcome::NotFound => {
            if is_local_owner && destroyed {
                CloseOutcome::Closed
            } else {
                CloseOutcome::NotFound
            }
        }
    });
    let _ = reply.send(final_result);
}

/// The last shown window guard for a removal of window `id` (`cs window rm`,
/// the launcher's Close): its native label resolves as the hide's does, and a
/// control terminal's id is its label.
fn close_refusal_host<D: DesktopActionHost>(
    app: &D,
    state: &AppState,
    id: &str,
) -> Result<(), String> {
    let label = app.resolve_window_label(id);
    app.last_window_check(state, &label, Gesture::Close)
}

async fn set_remote_window_label(
    state: &Arc<AppState>,
    window_id: &str,
    label: &str,
) -> Result<(), String> {
    let Some((devserver_id, record)) = state.devserver_feed.record_for_window_id(window_id) else {
        return Err(format!("window {window_id} was not found"));
    };
    let Some(conn) = state.devservers.get(&devserver_id) else {
        return Err(format!("devserver {devserver_id} is not connected"));
    };
    crate::devserver::set_window_label(&conn, &record.window_id, label).await
}

async fn request_remote_tmux(
    state: &Arc<AppState>,
    library_id: &str,
    connection: &str,
    request: chan_server::TmuxRequest,
) -> Result<(), String> {
    let Some(id) = state.devserver_feed.devserver_id_for_library(library_id) else {
        return Err(format!("library {library_id} is not connected"));
    };
    let Some(conn) = state.devservers.get(&id) else {
        return Err(format!("devserver {id} is not connected"));
    };
    crate::devserver::tmux_request(&conn, connection, request).await
}

/// Run `f` on the Tauri main thread and await its result. Tauri window
/// ops must run there; this bridges the async consumer task to it.
pub(crate) async fn on_main<T: Send + 'static>(
    app: &AppHandle,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let _ = tx.send(f());
    })
    .map_err(|e| format!("scheduling on main thread: {e}"))?;
    rx.await
        .map_err(|_| "main-thread task dropped before replying".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::handoff_row::Desktop;
    use tauri::{Manager, Runtime};

    /// Synchronous hide commit for unit tests.
    fn hide_window<R: Runtime>(app: &AppHandle<R>, id: &str) -> Result<(), String> {
        let label = serve::resolve_window_label(app, id);
        match app.get_webview_window(&label) {
            Some(w) => {
                let state = Arc::clone(app.state::<Arc<AppState>>().inner());
                last_window::check(app, &state, &label, Gesture::Hide)?;
                state.mark_silent_hide(&label);
                w.close().map_err(|e| {
                    state.take_silent_hide(&label);
                    format!("hiding {id}: {e}")
                })
            }
            None => Ok(()),
        }
    }

    fn close_refusal<R: Runtime>(
        app: &AppHandle<R>,
        state: &AppState,
        id: &str,
    ) -> Result<(), String> {
        let label = serve::resolve_window_label(app, id);
        last_window::check(app, state, &label, Gesture::Close)
    }

    fn own_home(test: &str) -> bool {
        crate::embedded::in_own_chan_home(&format!("window_ops::tests::{test}"))
    }

    /// `cs window new` opens a window of a workspace the launcher turned on:
    /// the host mounted it, and the desktop's own map of what it serves never
    /// saw it.
    #[test]
    fn cs_window_new_opens_a_window_of_a_workspace_the_launcher_turned_on() {
        if !own_home("cs_window_new_opens_a_window_of_a_workspace_the_launcher_turned_on") {
            return;
        }
        let desktop = Desktop::new();
        let root = tempfile::tempdir().expect("root");
        let stored = desktop.register(root.path());
        let key = stored.to_string_lossy().into_owned();
        desktop
            .runtime
            .block_on(desktop.embedded().open_workspace(&key))
            .expect("the host mounts the workspace");
        let opened = desktop
            .runtime
            .block_on(new_workspace_window(&desktop.state, &key, true));
        assert!(
            opened.is_ok(),
            "cs window new refused a workspace the host serves: {opened:?}"
        );
        assert_eq!(
            desktop.window_paths(),
            [stored],
            "cs window new did not open a window under the registry row"
        );
    }

    /// `cs window new` replies with the window's id as the registry stores
    /// it, the one `--window` and `cs window open`, `hide` and `rm` take.
    #[test]
    fn cs_window_new_replies_with_the_id_the_registry_stores() {
        if !own_home("cs_window_new_replies_with_the_id_the_registry_stores") {
            return;
        }
        let desktop = Desktop::new();
        let root = tempfile::tempdir().expect("root");
        let stored = desktop.register(root.path());
        let key = stored.to_string_lossy().into_owned();
        desktop
            .runtime
            .block_on(desktop.embedded().open_workspace(&key))
            .expect("the host mounts the workspace");
        let replied = desktop
            .runtime
            .block_on(new_workspace_window(&desktop.state, &key, true))
            .expect("cs window new opens a window of the workspace");
        let stored_ids: Vec<String> = desktop
            .embedded()
            .workspace_window_paths_for_tests()
            .into_iter()
            .map(|(window_id, _)| window_id)
            .collect();
        assert_eq!(
            stored_ids,
            [replied],
            "cs window new replied with an id the registry does not store"
        );
    }

    /// A standalone terminal's `cs window new` replies the same way for the
    /// terminal window it opens.
    #[test]
    fn cs_window_new_in_a_standalone_terminal_replies_with_the_id_the_registry_stores() {
        if !own_home(
            "cs_window_new_in_a_standalone_terminal_replies_with_the_id_the_registry_stores",
        ) {
            return;
        }
        let desktop = Desktop::new();
        let replied = desktop
            .runtime
            .block_on(serve::spawn_local_terminal_window(Arc::clone(
                &desktop.state,
            )))
            .expect("cs window new opens a terminal window");
        let stored_ids: Vec<String> = desktop
            .embedded()
            .host_for_tests()
            .window_registry()
            .expect("the local window registry is installed")
            .snapshot()
            .into_iter()
            .filter(|row| row.kind == chan_server::WindowKind::Terminal)
            .map(|row| row.window_id)
            .collect();
        assert_eq!(
            stored_ids,
            [replied],
            "cs window new replied with an id the registry does not store"
        );
    }

    #[test]
    fn new_window_requests_raise_only_with_focus() {
        let source = include_str!("window_ops.rs")
            .split_once("\n#[cfg(test)]")
            .expect("production precedes tests")
            .0;
        let arm = source
            .split_once("DesktopWindowOp::New { kind, focus, reply } => {")
            .expect("new window arm")
            .1
            .split_once("DesktopWindowOp::Open {")
            .expect("open window arm follows new window arm")
            .0;
        assert!(arm.contains("mint_new_window(&state, kind, focus).await"));
        assert!(
            !arm.contains("let focus ="),
            "the request focus must not be shadowed"
        );
        assert!(arm.contains("raise_target_after_mint(focus, &result)"));
        assert!(arm.contains("let label = serve::resolve_window_label(&app, id);"));
        assert!(arm.contains("crate::raise_new_terminal_window(app, state, label, None);"));
        assert_eq!(arm.matches("raise_new_terminal_window(").count(), 1);
        assert!(source.contains("serve::spawn_local_terminal_window_with_focus("));
        assert!(source.contains("new_workspace_window(state, &key, focus).await"));
        assert!(source.contains("DesktopWindowOp::Open { id, reply } => {\n            request_focus_for_open(&state, &id);"));
        let builder = include_str!("serve.rs")
            .split_once("let res = app.run_on_main_thread(move || {")
            .expect("native builder runs on the main thread")
            .1
            .split_once("let result = match builder.build()")
            .expect("native build follows focus choice")
            .0;
        assert!(builder.contains(
            "let initial_focus = requested_initial_focus(state.inner(), &library_owned, &session_owned);"
        ));
        assert!(builder.contains("builder.transparent(true).focused(initial_focus)"));
        assert!(!builder.contains("clear_initial_focus_suppression"));
        let native_build = include_str!("serve.rs")
            .split_once("let result = match builder.build() {\n            Ok(window) => {")
            .expect("successful native build")
            .1;
        let built = native_build
            .split_once("Err(e) => {")
            .expect("failed build follows successful build")
            .0;
        assert!(built.contains(
            "if library_owned == LOCAL_MACHINE {\n                    if let Some(embedded) = state.embedded() {\n                        embedded.clear_initial_focus_suppression(&session_owned);"
        ));
        let failed = native_build
            .split_once("Err(e) => {")
            .expect("failed native build")
            .1
            .split_once("completion(result);")
            .expect("completion follows native build")
            .0;
        assert!(!failed.contains("clear_initial_focus_suppression"));
    }

    #[test]
    fn only_a_focused_successful_mint_requests_raise() {
        let minted = Ok("window-1".to_string());
        let refused = Err("mint refused".to_string());
        assert_eq!(raise_target_after_mint(false, &minted), None);
        assert_eq!(raise_target_after_mint(true, &minted), Some("window-1"));
        assert_eq!(raise_target_after_mint(true, &refused), None);
    }

    #[test]
    fn new_window_mints_carry_initial_focus_to_the_builder() {
        if !own_home("new_window_mints_carry_initial_focus_to_the_builder") {
            return;
        }
        let desktop = Desktop::new();
        let root = tempfile::tempdir().expect("root");
        let stored = desktop.register(root.path());
        let key = stored.to_string_lossy().into_owned();
        desktop
            .runtime
            .block_on(desktop.embedded().open_workspace(&key))
            .expect("workspace mounted");

        for focus in [false, true] {
            let workspace = desktop
                .runtime
                .block_on(mint_new_window(
                    &desktop.state,
                    NewWindowKind::Workspace { key: key.clone() },
                    focus,
                ))
                .expect("workspace mint");
            assert_eq!(
                serve::requested_initial_focus(&desktop.state, "local", &workspace),
                focus
            );

            let terminal = desktop
                .runtime
                .block_on(mint_new_window(
                    &desktop.state,
                    NewWindowKind::Terminal,
                    focus,
                ))
                .expect("terminal mint");
            assert_eq!(
                serve::requested_initial_focus(&desktop.state, "local", &terminal),
                focus
            );
            if !focus {
                assert!(!serve::requested_initial_focus(
                    &desktop.state,
                    "local",
                    &terminal
                ));
                desktop
                    .embedded()
                    .clear_initial_focus_suppression(&terminal);
                assert!(serve::requested_initial_focus(
                    &desktop.state,
                    "local",
                    &terminal
                ));
            }
        }

        let pending = desktop
            .runtime
            .block_on(mint_new_window(
                &desktop.state,
                NewWindowKind::Terminal,
                false,
            ))
            .expect("pending background mint");
        request_focus_for_open(&desktop.state, &pending);
        assert!(serve::requested_initial_focus(
            &desktop.state,
            "local",
            &pending
        ));
        let labeled = desktop
            .runtime
            .block_on(mint_new_window(
                &desktop.state,
                NewWindowKind::Terminal,
                false,
            ))
            .expect("labeled background mint");
        request_focus_for_open(&desktop.state, &format!("local::{labeled}"));
        assert!(serve::requested_initial_focus(
            &desktop.state,
            "local",
            &labeled
        ));
        assert!(serve::requested_initial_focus(
            &desktop.state,
            "lib-remote",
            "w-unknown"
        ));
    }

    /// `cs window hide` and the launcher's Hide on chan's last shown window
    /// are refused while a hidden window's terminal lives: the reply carries
    /// the guard's sentence and the window is neither flagged nor closed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hide_of_the_last_shown_window_is_refused_with_the_reason() {
        let desk = crate::last_window::tests::Desk::new().await;
        let shown = desk.window("local::w-shown");
        desk.window("local::w-hidden");
        desk.state.bury_window("local::w-hidden", "Hidden");
        let url = desk
            .embedded()
            .open_terminal_with_command("true".into())
            .await
            .unwrap()
            .0;
        desk.embedded()
            .spawn_terminal_for_tests(&url, Some("w-hidden"))
            .await;
        let refused = hide_window(desk.app.handle(), "w-shown");
        assert!(
            matches!(&refused, Err(sentence) if sentence.starts_with("this is chan's last shown window: hiding it")),
            "got {refused:?}"
        );
        assert!(
            !desk.state.take_silent_hide("local::w-shown"),
            "a refused hide flagged the window for a bury"
        );
        assert!(
            shown.is_visible().unwrap_or(true),
            "a refused hide closed the window"
        );
        // A second shown window lets the same hide go ahead.
        desk.window("local::w-other");
        assert_eq!(hide_window(desk.app.handle(), "w-shown"), Ok(()));
    }

    /// With no live terminal the hide of the last shown window goes ahead as
    /// it always has.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hide_of_the_last_shown_window_with_no_live_terminal_goes_ahead() {
        let desk = crate::last_window::tests::Desk::new().await;
        desk.window("local::w-last");
        assert_eq!(hide_window(desk.app.handle(), "w-last"), Ok(()));
        assert!(
            desk.state.take_silent_hide("local::w-last"),
            "the hide flagged the window for its bury"
        );
    }

    /// `cs window rm` and the launcher's Close of chan's last shown window
    /// ask the guard by the window's bare id, as the bridge sends it: the
    /// sessions of other windows refuse it, its own do not.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_removal_of_the_last_shown_window_is_refused_for_other_windows_terminals() {
        let desk = crate::last_window::tests::Desk::new().await;
        desk.window("local::w-last");
        let url = desk
            .embedded()
            .open_terminal_with_command("true".into())
            .await
            .unwrap()
            .0;
        desk.embedded()
            .spawn_terminal_for_tests(&url, Some("w-last"))
            .await;
        assert_eq!(
            close_refusal(desk.app.handle(), &desk.state, "w-last"),
            Ok(()),
            "the window's own shell ends with the forced removal"
        );
        desk.embedded()
            .spawn_terminal_for_tests(&url, Some("w-hidden"))
            .await;
        let refused = close_refusal(desk.app.handle(), &desk.state, "w-last");
        assert!(
            matches!(&refused, Err(sentence) if sentence.contains("end 1 other running terminal session(s)")),
            "got {refused:?}"
        );
    }

    /// The removal's reply is the guard's, before the close discards or
    /// destroys anything; `close_window` takes the production app, which the
    /// mock runtime cannot stand in for, so its order is pinned here.
    #[test]
    fn a_removal_asks_the_guard_before_it_discards_or_destroys() {
        const WINDOW_OPS_RS: &str = include_str!("window_ops.rs");
        let body = WINDOW_OPS_RS
            .split_once("\npub(crate) async fn close_window<")
            .expect("close_window")
            .1;
        let body = &body[..body.find("\n}\n").expect("close_window ends")];
        let guard = body
            .find("close_refusal_host(&app, &state, &id)")
            .expect("guard call");
        for later in [
            "close_devserver_control_terminal",
            "discard_window",
            "destroy_window(",
        ] {
            let at = body
                .find(later)
                .unwrap_or_else(|| panic!("{later} in close_window"));
            assert!(guard < at, "{later} runs before the guard");
        }
    }

    /// `cs window new` in a relinked root the boot restored opens a window
    /// under its registry row: the key a workspace's control socket sends is
    /// the root the row stores.
    #[cfg(unix)]
    #[test]
    fn cs_window_new_opens_a_window_of_a_restored_relinked_root_under_its_row() {
        if !own_home("cs_window_new_opens_a_window_of_a_restored_relinked_root_under_its_row") {
            return;
        }
        let desktop = Desktop::new();
        let root = crate::tests::handoff_row::Relinked::register(&desktop);
        desktop.restore(&root.stored);
        let key = root.stored.to_string_lossy().into_owned();
        let opened = desktop
            .runtime
            .block_on(new_workspace_window(&desktop.state, &key, true));
        assert!(
            opened.is_ok(),
            "cs window new refused a restored relinked root: {opened:?}"
        );
        assert_eq!(
            desktop.window_paths(),
            std::slice::from_ref(&root.stored),
            "cs window new did not open a window under the registry row"
        );
    }
}

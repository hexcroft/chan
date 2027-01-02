use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chan_workspace::home_writer_guard::HomeWriterGuard;

use crate::devserver::management::{
    emit_devserver_token_marker, health_ok, request_devserver_shutdown, ShutdownRequestOutcome,
    DEVSERVER_TOKEN_WAIT,
};
use crate::devserver::persisted::{
    devserver_addr_from_persisted_args, devserver_chan_home, devserver_log_path,
    keeps_recorded_service_path, launch_agent_path, read_launch_agent_plist,
    recorded_launch_agent_search_path,
};
use crate::devserver::relaunch::resolve_relaunchable_exe;
use crate::devserver::supervisor::{
    current_uid, launchctl, launchd_domain_target, launchd_is_failed, launchd_service_absent,
    launchd_service_target, probe_launchd_activity, run_tool, wait_until_launchd_active,
    wait_until_launchd_stopped, LaunchdActivity, DEVSERVER_LAUNCHD_LABEL,
};
use crate::devserver::watchdog::{run_health_watchdog, DaemonLiveness};

// ---------------------------------------------------------------------------
// macOS launchd backend -- mirrors the systemd backend above. The functions are
// always compiled (they only shell out to `launchctl`) and called only under
// `cfg!(target_os = "macos")`; the pure helpers stay unit-testable on any host.
// ---------------------------------------------------------------------------

/// Address written into the installed LaunchAgent command, when readable.
fn installed_launch_agent_addr() -> Option<SocketAddr> {
    read_launch_agent_plist()
        .as_deref()
        .and_then(devserver_addr_from_persisted_args)
}

/// `chan devserver start --service=launchd`: ensure the agent is up
/// (write/enable/bootstrap when it is not already running), then return. A
/// LaunchAgent in the `gui/<uid>` domain outlives the launching shell and the
/// GUI login session (it does NOT survive a full logout; that would need a root
/// LaunchDaemon). Idempotent: a no-op (beyond re-providing the token) when it is
/// already active.
pub(super) async fn start_devserver_under_launchd(
    writer: HomeWriterGuard,
    addr: SocketAddr,
) -> Result<()> {
    let uid = current_uid().await?;
    match probe_launchd_activity(uid).await {
        LaunchdActivity::Active(_) => {
            emit_devserver_token_marker(installed_launch_agent_addr(), DEVSERVER_TOKEN_WAIT)
                .await?;
            eprintln!(
                "chan devserver: the launchd agent {DEVSERVER_LAUNCHD_LABEL} is already running."
            );
            return Ok(());
        }
        LaunchdActivity::Indeterminate(reason) => {
            anyhow::bail!(
                "chan devserver: could not determine whether the launchd agent is running \
                 ({reason}); refusing to run bootout on an uncertain service"
            );
        }
        LaunchdActivity::Inactive => {}
    }
    bootstrap_launch_agent(writer, uid, addr).await?;
    eprintln!("chan devserver: started the launchd agent {DEVSERVER_LAUNCHD_LABEL} (bind={addr}).");
    Ok(())
}

/// `chan devserver join --service=launchd`: ensure the agent is running (start
/// it if down, re-attach if up), then stay attached and follow its log until
/// Ctrl-C. Unlike `start` it does not return until the agent stops or the user
/// detaches.
pub(super) async fn join_devserver_under_launchd(
    writer: HomeWriterGuard,
    addr: SocketAddr,
) -> Result<()> {
    let uid = current_uid().await?;

    match probe_launchd_activity(uid).await {
        LaunchdActivity::Active(_) => {
            drop(writer);
            // Re-attaching to a running agent. Its stdout (with the launch URL and marker)
            // goes to the log file, not this terminal, so the supervisor re-provides
            // the token contract itself (see emit_devserver_token_marker).
            emit_devserver_token_marker(installed_launch_agent_addr(), DEVSERVER_TOKEN_WAIT)
                .await?;
            eprintln!(
                "chan devserver: re-attaching to the running launchd agent \
                 {DEVSERVER_LAUNCHD_LABEL}"
            );
        }
        LaunchdActivity::Indeterminate(reason) => {
            anyhow::bail!(
                "chan devserver: could not determine whether the launchd agent is running \
                 ({reason}); refusing to run bootout on an uncertain service"
            );
        }
        LaunchdActivity::Inactive => {
            bootstrap_launch_agent(writer, uid, addr).await?;
            eprintln!(
                "chan devserver: started the launchd agent {DEVSERVER_LAUNCHD_LABEL} \
                 (bind={addr})"
            );
        }
    }

    run_health_watchdog(
        &addr.to_string(),
        DaemonLiveness::Launchd { uid },
        &format!("launchd agent {DEVSERVER_LAUNCHD_LABEL}"),
    )
    .await
}

/// (Re)register and start the launchd agent for `addr`: rewrite the plist
/// (current binary + `addr`), bootout any stale registration, enable, bootstrap,
/// and wait until active and serving `/api/health`. Surfaces the bearer token.
/// Shared by `start` and `join`; `restart` runs the reload phase through the
/// detached helper.
async fn bootstrap_launch_agent(writer: HomeWriterGuard, uid: u32, addr: SocketAddr) -> Result<()> {
    let plist = write_devserver_launch_agent(addr)?;
    eprintln!("chan devserver: wrote {}", plist.display());
    activate_launch_agent(writer, uid, &plist, addr).await?;
    // Same direct-emit contract as the systemd path: the service logs its
    // launch URL and marker to the log file, invisible to this terminal, so
    // surface the persisted token marker and a URL for the requested fixed
    // address; fail loud if the token never lands.
    emit_devserver_token_marker(Some(addr), DEVSERVER_TOKEN_WAIT).await?;
    Ok(())
}

/// Upper bound on waiting for `launchctl bootout` to finish draining and
/// unloading the previous agent before running `bootstrap` (covers HTTP drain
/// plus tenant, workspace, and extension teardown).
const LAUNCHD_UNLOAD_TIMEOUT: Duration = Duration::from_secs(20);

/// Bootout any stale launchd registration, wait for the old instance to unload,
/// release `writer` (the shared home guard is dropped before bootstrap so a
/// concurrent exclusive writer is not held off across launch and the reloaded
/// agent acquires its own shared guard on startup), enable and bootstrap the
/// written `plist`, and wait until the replacement agent is active and serving
/// `/api/health` on `addr`.
async fn activate_launch_agent(
    writer: HomeWriterGuard,
    uid: u32,
    plist: &Path,
    addr: SocketAddr,
) -> Result<()> {
    let service = launchd_service_target(uid);
    // Clear any stale (loaded-but-dead, or running) registration so the freshly
    // written plist takes effect; best-effort, it errors when nothing is loaded.
    let _ = run_tool("launchctl", &["bootout", service.as_str()]).await;
    if !wait_until_launchd_stopped(uid, LAUNCHD_UNLOAD_TIMEOUT).await {
        anyhow::bail!(
            "chan devserver: the launchd agent {DEVSERVER_LAUNCHD_LABEL} \
             did not unload within {}s after bootout:\n{}",
            LAUNCHD_UNLOAD_TIMEOUT.as_secs(),
            recent_launchd_log().await
        );
    }
    drop(writer);
    launchctl(&["enable", service.as_str()]).await?;
    let plist_arg = plist.to_string_lossy();
    launchctl(&["bootstrap", &launchd_domain_target(uid), plist_arg.as_ref()]).await?;
    if !wait_until_launchd_active(uid, Duration::from_secs(10)).await {
        anyhow::bail!(
            "chan devserver: the launchd agent {DEVSERVER_LAUNCHD_LABEL} \
             failed to start:\n{}",
            recent_launchd_log().await
        );
    }
    wait_until_launchd_healthy(uid, addr, Duration::from_secs(10)).await?;
    Ok(())
}

/// Poll `/api/health` on the replacement agent's exact address so `restart`
/// and `start` confirm the new devserver is actually serving before surfacing
/// the persisted bearer token.
async fn wait_until_launchd_healthy(uid: u32, addr: SocketAddr, timeout: Duration) -> Result<()> {
    if addr.port() == 0 {
        return Ok(());
    }
    let dial = crate::local_listener::resolve_exact(addr)?;
    let client = crate::http_client::local_devserver(Duration::from_secs(2))?;
    let url = format!("http://{dial}/api/health");
    let deadline = Instant::now() + timeout;
    loop {
        if health_ok(&client, &url, Duration::from_secs(2)).await {
            return Ok(());
        }
        if launchd_is_failed(uid).await || Instant::now() >= deadline {
            anyhow::bail!(
                "chan devserver: the launchd agent {DEVSERVER_LAUNCHD_LABEL} \
                 did not become healthy on {dial}:\n{}",
                recent_launchd_log().await
            );
        }
        tokio::time::sleep(
            Duration::from_millis(150).min(deadline.saturating_duration_since(Instant::now())),
        )
        .await;
    }
}

/// Hidden detached child command (`chan __restart-devserver --backend=launchd`):
/// verifies home compatibility via `HomeWriterGuard`, performs warm
/// `preserve_sessions` handover (or destructive drain under `--kill-sessions`)
/// against `old_addr` captured before the plist rewrite, reloads the LaunchAgent
/// plist written by the parent process, and confirms `/api/health` on `addr`.
pub(crate) async fn run_launchd_restart_child(
    addr: SocketAddr,
    old_addr: Option<SocketAddr>,
    force: bool,
    kill_sessions: bool,
) -> Result<()> {
    let writer = HomeWriterGuard::acquire_shared()?;
    let uid = current_uid().await?;
    let plist = launch_agent_path()?;
    let staged_plist = staged_launch_agent_path(&plist);
    let old_addr = old_addr.filter(|a| a.port() != 0);
    let chan_home_for_epoch = chan_workspace::paths::config_dir();
    let target_sidecar_epoch = chan_server::read_sidecar_owner_epoch(&chan_home_for_epoch);

    if !kill_sessions {
        let service = launchd_service_target(uid);
        let prep_res = ensure_launchd_inactive_before_bootout(
            &service,
            old_addr,
            force,
            || probe_launchd_activity(uid),
            |a| request_devserver_shutdown(a, true),
            wait_until_launchd_warm_exit,
            || async { run_tool("launchctl", &["kill", "SIGKILL", service.as_str()]).await },
            Duration::from_secs(10),
            Duration::from_secs(5),
            LAUNCHD_UNLOAD_TIMEOUT,
            4,
        )
        .await;
        if let Err(err) = prep_res {
            let _ = std::fs::remove_file(&staged_plist);
            return Err(err);
        }

        // Only promote the staged replacement plist once warm handover (or
        // verified forced takeover to Inactive) is complete, so a failed
        // handover leaves the live plist recording the running agent's
        // original address for retry or stop.
        if staged_plist.exists() {
            std::fs::rename(&staged_plist, &plist).with_context(|| {
                format!(
                    "promoting staged plist {} -> {}",
                    staged_plist.display(),
                    plist.display()
                )
            })?;
        } else if !plist.exists() {
            write_devserver_launch_agent(addr)?;
        }
        activate_launch_agent(writer, uid, &plist, addr).await?;
    } else {
        // Keep the replacement plist staged until bootout, unload, and
        // orphaned-sidecar sweep all succeed so an early error leaves the
        // live plist intact for retry or stop.
        let service = launchd_service_target(uid);
        let output = match run_tool("launchctl", &["bootout", service.as_str()]).await {
            Ok(out) => out,
            Err(err) => {
                let _ = std::fs::remove_file(&staged_plist);
                return Err(err);
            }
        };
        let bootout_stderr = String::from_utf8_lossy(&output.stderr);
        let bootout_not_loaded = !output.status.success()
            && launchd_service_absent(output.status.code(), &bootout_stderr);
        if !output.status.success() && !bootout_not_loaded {
            let _ = std::fs::remove_file(&staged_plist);
            anyhow::bail!(
                "chan devserver: `launchctl bootout {service}` failed (exit {:?}: {})",
                output.status.code(),
                bootout_stderr.trim()
            );
        }
        if !wait_until_launchd_stopped(uid, LAUNCHD_UNLOAD_TIMEOUT).await {
            let _ = std::fs::remove_file(&staged_plist);
            anyhow::bail!(
                "chan devserver: the launchd agent {DEVSERVER_LAUNCHD_LABEL} \
                 did not unload within {}s after bootout:\n{}",
                LAUNCHD_UNLOAD_TIMEOUT.as_secs(),
                recent_launchd_log().await
            );
        }
        let closed = match chan_server::sweep_orphaned_sidecars_for_stop(
            &chan_home_for_epoch,
            None,
            target_sidecar_epoch,
        )
        .await
        .context(
            "chan devserver: could not confirm orphaned sidecar terminals closed \
             before cold restart",
        ) {
            Ok(closed) => closed,
            Err(err) => {
                let _ = std::fs::remove_file(&staged_plist);
                return Err(err);
            }
        };
        if closed > 0 {
            eprintln!("chan devserver: closed {closed} orphaned sidecar terminal(s).");
        }
        if staged_plist.exists() {
            std::fs::rename(&staged_plist, &plist).with_context(|| {
                format!(
                    "promoting staged plist {} -> {}",
                    staged_plist.display(),
                    plist.display()
                )
            })?;
        } else if !plist.exists() {
            write_devserver_launch_agent(addr)?;
        }
        drop(writer);
        launchctl(&["enable", service.as_str()]).await?;
        let plist_arg = plist.to_string_lossy();
        launchctl(&["bootstrap", &launchd_domain_target(uid), plist_arg.as_ref()]).await?;
        if !wait_until_launchd_active(uid, Duration::from_secs(10)).await {
            anyhow::bail!(
                "chan devserver: the launchd agent {DEVSERVER_LAUNCHD_LABEL} \
                 failed to start:\n{}",
                recent_launchd_log().await
            );
        }
        wait_until_launchd_healthy(uid, addr, Duration::from_secs(10)).await?;
    }
    eprintln!("chan devserver: reloaded the launchd agent {DEVSERVER_LAUNCHD_LABEL}.");
    Ok(())
}

/// Bounded pre-`bootout` gate for warm launchd restarts (`!kill_sessions`).
///
/// Loops `probe_activity` until `LaunchdActivity::Inactive` (or a legacy
/// `v0.140.0` daemon returning `LegacyUnsupported`), trying warm POST first on
/// every running PID (including any `KeepAlive` respawn) and only escalating
/// to a verified `launchctl kill SIGKILL` + departure check when `force` is
/// set. Fails closed with no `bootout` or plist promotion on `Indeterminate`,
/// `Active(None)`, failed kill/departure, or exhausted respawn rounds.
#[allow(clippy::too_many_arguments)]
async fn ensure_launchd_inactive_before_bootout<PF, PFut, SF, SFut, WF, WFut, KF, KFut>(
    service: &str,
    old_addr: Option<SocketAddr>,
    force: bool,
    mut probe_activity: PF,
    mut request_warm_shutdown: SF,
    mut wait_warm_exit: WF,
    mut run_kill: KF,
    warm_exit_timeout: Duration,
    depart_timeout: Duration,
    unload_timeout: Duration,
    max_rounds: usize,
) -> Result<()>
where
    PF: FnMut() -> PFut,
    PFut: std::future::Future<Output = LaunchdActivity>,
    SF: FnMut(SocketAddr) -> SFut,
    SFut: std::future::Future<Output = ShutdownRequestOutcome>,
    WF: FnMut(SocketAddr, Duration) -> WFut,
    WFut: std::future::Future<Output = bool>,
    KF: FnMut() -> KFut,
    KFut: std::future::Future<Output = Result<std::process::Output>>,
{
    let mut next_activity: Option<LaunchdActivity> = None;
    for round in 0..max_rounds.max(1) {
        let activity = match next_activity.take() {
            Some(pre_probed) => pre_probed,
            None => probe_activity().await,
        };
        match activity {
            LaunchdActivity::Inactive => return Ok(()),
            LaunchdActivity::Indeterminate(reason) => {
                anyhow::bail!(
                    "chan devserver: could not verify launchd agent state before bootout \
                     ({reason}); refusing to fall through to destructive bootout so live \
                     terminal sessions stay intact"
                );
            }
            LaunchdActivity::Active(None) => {
                anyhow::bail!(
                    "chan devserver: launchd agent is active without a reported PID; \
                     refusing to fall through to destructive bootout so live terminal \
                     sessions stay intact"
                );
            }
            LaunchdActivity::Active(Some(pid)) => {
                if let Some(a) = old_addr {
                    match request_warm_shutdown(a).await {
                        ShutdownRequestOutcome::Accepted => {
                            let timeout = if round == 0 {
                                warm_exit_timeout
                            } else {
                                depart_timeout
                            };
                            if wait_warm_exit(a, timeout).await {
                                // The HTTP health listener closed because `pid`
                                // accepted warm shutdown and is now sealing
                                // sidecars before exiting. Poll until that same
                                // acknowledged PID departs (bounded by
                                // `unload_timeout`) instead of re-POSTing to its
                                // closed listener; only re-POST if a DIFFERENT
                                // active PID respawns.
                                let depart_deadline = Instant::now() + unload_timeout;
                                let mut departed_to_other = false;
                                let mut last_uncertain: Option<LaunchdActivity> = None;
                                loop {
                                    match probe_activity().await {
                                        LaunchdActivity::Inactive => return Ok(()),
                                        LaunchdActivity::Active(Some(new_pid))
                                            if new_pid != pid =>
                                        {
                                            next_activity =
                                                Some(LaunchdActivity::Active(Some(new_pid)));
                                            departed_to_other = true;
                                            break;
                                        }
                                        LaunchdActivity::Active(Some(_)) => {
                                            last_uncertain = None;
                                        }
                                        other => {
                                            last_uncertain = Some(other);
                                        }
                                    }
                                    if Instant::now() >= depart_deadline {
                                        break;
                                    }
                                    let sleep_for = Duration::from_millis(50).min(
                                        depart_deadline.saturating_duration_since(Instant::now()),
                                    );
                                    tokio::time::sleep(sleep_for).await;
                                }
                                if departed_to_other {
                                    continue;
                                }
                                if let Some(LaunchdActivity::Indeterminate(reason)) = last_uncertain
                                {
                                    anyhow::bail!(
                                        "chan devserver: could not verify launchd agent state \
                                         after warm shutdown ({reason}); refusing to fall through \
                                         to destructive bootout so live terminal sessions stay \
                                         intact"
                                    );
                                }
                                if matches!(last_uncertain, Some(LaunchdActivity::Active(None))) {
                                    anyhow::bail!(
                                        "chan devserver: launchd agent stayed active without a \
                                         reported PID after warm shutdown; refusing to fall \
                                         through to destructive bootout so live terminal sessions \
                                         stay intact"
                                    );
                                }
                                if !force {
                                    anyhow::bail!(
                                        "chan devserver: launchd agent (pid {pid}) on {a} \
                                         acknowledged warm shutdown but did not exit within {}s; \
                                         live terminal sessions were left untouched. Retry with \
                                         --force for a crash-grade bounce or --kill-sessions to \
                                         close terminals.",
                                        unload_timeout.as_secs()
                                    );
                                }
                                eprintln!(
                                    "chan devserver: launchd agent (pid {pid}) on {a} did not \
                                     depart within {}s after warm shutdown; proceeding with \
                                     --force crash-grade takeover.",
                                    unload_timeout.as_secs()
                                );
                            } else {
                                if !force {
                                    anyhow::bail!(
                                        "chan devserver: launchd agent (pid {pid}) on {a} \
                                         acknowledged warm shutdown but did not exit within {}s; \
                                         live terminal sessions were left untouched. Retry with \
                                         --force for a crash-grade bounce or --kill-sessions to \
                                         close terminals.",
                                        timeout.as_secs()
                                    );
                                }
                                eprintln!(
                                    "chan devserver: launchd agent (pid {pid}) on {a} did not \
                                     exit after warm shutdown; proceeding with --force \
                                     crash-grade takeover."
                                );
                            }
                        }
                        ShutdownRequestOutcome::LegacyUnsupported => {
                            eprintln!(
                                "chan devserver: launchd agent on {a} predates graceful \
                                 shutdown endpoint; reloading via launchctl bootout."
                            );
                            return Ok(());
                        }
                        ShutdownRequestOutcome::Failed(reason) if !force => {
                            anyhow::bail!(
                                "chan devserver: could not confirm warm shutdown with the \
                                 launchd agent (pid {pid}) on {a}: {reason}. Live terminal \
                                 sessions were left untouched; retry with --force for a \
                                 crash-grade bounce or --kill-sessions to close terminals."
                            );
                        }
                        ShutdownRequestOutcome::Failed(reason) => {
                            eprintln!(
                                "chan devserver: warm shutdown probe to {a} (pid {pid}) \
                                 failed ({reason}); proceeding with --force crash-grade \
                                 takeover."
                            );
                        }
                    }
                } else if !force {
                    anyhow::bail!(
                        "chan devserver: launchd agent (pid {pid}) is running but its \
                         previously bound address could not be read; live terminal sessions \
                         were left untouched. Retry with --force for a crash-grade bounce or \
                         --kill-sessions to close terminals."
                    );
                } else {
                    eprintln!(
                        "chan devserver: launchd agent address unknown (pid {pid}); \
                         proceeding with --force crash-grade takeover."
                    );
                }

                ensure_force_kill_before_bootout(
                    service,
                    Some(pid),
                    &mut run_kill,
                    &mut probe_activity,
                    depart_timeout,
                )
                .await?;
            }
        }
    }
    anyhow::bail!(
        "chan devserver: launchd agent kept respawning across {} check(s); refusing to fall \
         through to destructive bootout so live terminal sessions stay intact",
        max_rounds.max(1)
    )
}

/// Deliver `SIGKILL` to the launchd service and verify the original process
/// departed before allowing `bootout` to run (so a failed `kill` can never
/// fall through to destructive `SIGTERM` teardown on live sidecars).
async fn ensure_force_kill_before_bootout<KF, KFut, PF, PFut>(
    service: &str,
    original_pid: Option<u32>,
    mut run_kill: KF,
    mut probe_activity: PF,
    depart_timeout: Duration,
) -> Result<()>
where
    KF: FnMut() -> KFut,
    KFut: std::future::Future<Output = Result<std::process::Output>>,
    PF: FnMut() -> PFut,
    PFut: std::future::Future<Output = LaunchdActivity>,
{
    let output = run_kill().await.with_context(|| {
        format!(
            "chan devserver: failed to invoke `launchctl kill SIGKILL {service}`; \
             refusing to fall through to destructive bootout"
        )
    })?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        if launchd_service_absent(output.status.code(), &stderr) {
            return Ok(());
        }
        anyhow::bail!(
            "chan devserver: `launchctl kill SIGKILL {service}` failed (exit {:?}: {}); \
             refusing to fall through to destructive bootout so live terminal sessions stay intact",
            output.status.code(),
            stderr.trim()
        );
    }

    let deadline = Instant::now() + depart_timeout;
    loop {
        if let Some(pid) = original_pid {
            if chan_workspace::lock::process_alive(pid)
                == chan_workspace::lock::ProcessLiveness::Dead
            {
                return Ok(());
            }
        }
        match probe_activity().await {
            LaunchdActivity::Inactive => return Ok(()),
            LaunchdActivity::Active(Some(pid)) if original_pid.is_some_and(|old| pid != old) => {
                return Ok(());
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "chan devserver: original launchd agent did not depart within {}s after SIGKILL; \
                 refusing to fall through to destructive bootout",
                depart_timeout.as_secs()
            );
        }
        tokio::time::sleep(
            Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())),
        )
        .await;
    }
}

/// Wait until `/api/health` stops answering on `addr` after a warm shutdown
/// request so `seal_flush_detach()` completes before `bootout`.
/// Returns `true` when the agent stopped answering before `timeout`.
async fn wait_until_launchd_warm_exit(addr: SocketAddr, timeout: Duration) -> bool {
    if addr.port() == 0 {
        return true;
    }
    let Ok(dial) = crate::local_listener::resolve_exact(addr) else {
        return true;
    };
    let Ok(client) = crate::http_client::local_devserver(Duration::from_secs(1)) else {
        return true;
    };
    let url = format!("http://{dial}/api/health");
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !health_ok(&client, &url, Duration::from_millis(500)).await {
            // Give the process a short moment to flush manifest + drop lock.
            tokio::time::sleep(Duration::from_millis(200)).await;
            return true;
        }
        tokio::time::sleep(
            Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
        )
        .await;
    }
    false
}

fn staged_launch_agent_path(plist: &Path) -> PathBuf {
    let mut name = plist.as_os_str().to_os_string();
    name.push(".staged");
    PathBuf::from(name)
}

/// `chan devserver restart --service=launchd`: stage the updated LaunchAgent
/// plist (preserving the caller's environment and TTY state) without
/// overwriting the installed plist yet, then run warm handover / reload inside
/// the detached helper. Only after warm handover succeeds does the helper
/// promote the staged plist, so a failed rebind leaves the live agent's
/// original address readable for retry or stop.
pub(super) async fn restart_devserver_under_launchd(
    writer: HomeWriterGuard,
    addr: SocketAddr,
    force: bool,
    kill_sessions: bool,
) -> Result<()> {
    let uid = current_uid().await?;
    let was_running = matches!(
        probe_launchd_activity(uid).await,
        LaunchdActivity::Active(_)
    );
    // Capture the running agent's bound address BEFORE staging any rewrite
    // (ignoring port 0 so an ephemeral plist never passes `:0` as a dial target).
    let old_addr = installed_launch_agent_addr().filter(|a| a.port() != 0);
    // Stage the replacement plist beside the live one so PATH harvesting sees
    // the caller's real environment while keeping the live plist intact if the
    // warm handover fails.
    let plist = launch_agent_path()?;
    let staged = staged_launch_agent_path(&plist);
    write_devserver_launch_agent_to(&staged, &plist, addr)?;
    eprintln!("chan devserver: staged {}", plist.display());
    if let Err(err) = crate::devserver_daemon::run_detached_launchd_restart(
        writer,
        addr,
        old_addr,
        force,
        kill_sessions,
    )
    .await
    {
        let _ = std::fs::remove_file(&staged);
        return Err(err);
    }
    emit_devserver_token_marker(Some(addr), DEVSERVER_TOKEN_WAIT).await?;
    eprintln!(
        "chan devserver: {} the launchd agent {DEVSERVER_LAUNCHD_LABEL} (bind={addr})",
        if was_running { "restarted" } else { "started" }
    );
    Ok(())
}

/// Disable the launchd service BEFORE calling `bootout` so a caller running
/// `chan devserver stop` from inside a hosted terminal cannot be killed by
/// `bootout`'s `SIGTERM` while leaving the agent enabled for next login.
async fn run_launchd_disable_and_bootout<F, Fut>(
    service: &str,
    mut run_cmd: F,
) -> Result<std::process::Output>
where
    F: FnMut(&'static str, String) -> Fut,
    Fut: std::future::Future<Output = Result<std::process::Output>>,
{
    // Persist the disable first so RunAtLoad does not relaunch it at login even
    // if `bootout` terminates a hosted-terminal caller. Best-effort: a no-op
    // when never enabled, and must not block `bootout`.
    let _ = run_cmd("disable", service.to_string()).await;
    run_cmd("bootout", service.to_string()).await
}

/// `chan devserver stop --service=launchd`: disable the agent first (so even a
/// hosted-terminal caller killed during `bootout` never leaves the agent
/// enabled), bootout the agent (sending `SIGTERM` so the devserver drains live
/// and pending sidecars server-side), wait for full unload, and run the
/// serialized fallback sidecar sweep to verify zero shims survive.
/// Idempotent: `bootout` errors when nothing is loaded, which we report as
/// already-stopped; `disable` is best-effort. The plist stays on disk, so
/// `status` can still show its last command; `start`/`restart` re-enable it.
pub(super) async fn stop_devserver_under_launchd() -> Result<()> {
    let uid = current_uid().await?;
    let service = launchd_service_target(uid);
    let chan_home = chan_workspace::paths::config_dir();
    let target_sidecar_epoch = chan_server::read_sidecar_owner_epoch(&chan_home);
    let activity = probe_launchd_activity(uid).await;
    let was_active = !matches!(activity, LaunchdActivity::Inactive);
    let output = run_launchd_disable_and_bootout(service.as_str(), |verb, svc| async move {
        run_tool("launchctl", &[verb, svc.as_str()]).await
    })
    .await?;
    let bootout_stderr = String::from_utf8_lossy(&output.stderr);
    let bootout_not_loaded =
        !output.status.success() && launchd_service_absent(output.status.code(), &bootout_stderr);
    if !output.status.success() && !bootout_not_loaded {
        anyhow::bail!(
            "chan devserver: `launchctl bootout {service}` failed (exit {:?}: {})",
            output.status.code(),
            bootout_stderr.trim()
        );
    }
    if (output.status.success() || was_active)
        && !wait_until_launchd_stopped(uid, LAUNCHD_UNLOAD_TIMEOUT).await
    {
        anyhow::bail!(
            "chan devserver: the launchd agent {DEVSERVER_LAUNCHD_LABEL} did not unload \
             within {}s after bootout:\n{}",
            LAUNCHD_UNLOAD_TIMEOUT.as_secs(),
            recent_launchd_log().await
        );
    }
    let closed =
        chan_server::sweep_orphaned_sidecars_for_stop(&chan_home, None, target_sidecar_epoch)
            .await
            .context("chan devserver: could not confirm all orphaned sidecar terminals stopped")?;
    if closed > 0 {
        eprintln!("chan devserver: closed {closed} orphaned sidecar terminal(s).");
    }
    if output.status.success() {
        eprintln!(
            "chan devserver: stopped and disabled the launchd agent {DEVSERVER_LAUNCHD_LABEL}."
        );
    } else {
        eprintln!(
            "chan devserver: the launchd agent {DEVSERVER_LAUNCHD_LABEL} is not running (disabled)."
        );
    }
    Ok(())
}

/// Write the LaunchAgent plist whose `ProgramArguments` run the resolved `chan`
/// CLI's foreground devserver on `addr`. Returns the plist path.
fn write_devserver_launch_agent(addr: SocketAddr) -> Result<PathBuf> {
    let plist_path = launch_agent_path()?;
    write_devserver_launch_agent_to(&plist_path, &plist_path, addr)?;
    Ok(plist_path)
}

fn write_devserver_launch_agent_to(
    dest_path: &Path,
    installed_path: &Path,
    addr: SocketAddr,
) -> Result<()> {
    use std::io::IsTerminal;
    let exe = resolve_relaunchable_exe()?;
    let log = devserver_log_path()?;
    if let Some(parent) = log.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    if let Some(parent) = dest_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    // launchd starts the agent with its own environment, so the plist
    // records a PATH for the same reason the systemd unit does, chosen by
    // the same rule.
    let installed = std::fs::read_to_string(installed_path).ok();
    let search_path = launch_agent_search_path(
        &std::env::var_os("PATH").unwrap_or_default(),
        installed.as_deref(),
        std::io::stdin().is_terminal(),
    );
    let plist = devserver_launch_agent_plist(
        &exe,
        addr,
        &log,
        devserver_chan_home().as_deref(),
        search_path.as_deref(),
    );
    std::fs::write(dest_path, plist).with_context(|| format!("writing {}", dest_path.display()))?;
    Ok(())
}

/// The `PATH` the LaunchAgent plist records when it replaces `installed`:
/// the one `installed` records when [`keeps_recorded_service_path`] says so,
/// else the entries of `current` that [`chan_systemd::service_search_path`]
/// keeps, the same filter the systemd unit applies.
fn launch_agent_search_path(
    current: &std::ffi::OsStr,
    installed: Option<&str>,
    interactive: bool,
) -> Option<String> {
    match installed.and_then(recorded_launch_agent_search_path) {
        Some(recorded) if keeps_recorded_service_path(current, interactive) => Some(recorded),
        _ => chan_systemd::service_search_path(current),
    }
}

/// Build the LaunchAgent plist XML. `RunAtLoad` starts it on bootstrap;
/// `KeepAlive`/`SuccessfulExit=false` restarts it only on a crash (the launchd
/// analogue of systemd `Restart=on-failure`); stdout/stderr go to `log`.
pub(super) fn devserver_launch_agent_plist(
    exe: &Path,
    addr: SocketAddr,
    log: &Path,
    chan_home: Option<&str>,
    search_path: Option<&str>,
) -> String {
    // launchd starts the agent with a fresh environment, so a CHAN_HOME-scoped
    // supervisor bakes it into the plist; else the agent runs against ~/.chan.
    // The PATH is the one `launch_agent_search_path` chose. The dict follows
    // ProgramArguments, where persisted_command_line reads the flags.
    let mut variables = String::new();
    for (key, value) in [("CHAN_HOME", chan_home), ("PATH", search_path)] {
        if let Some(value) = value {
            variables.push_str(&format!(
                "    <key>{key}</key>\n    <string>{}</string>\n",
                xml_escape(value)
            ));
        }
    }
    let environment = if variables.is_empty() {
        String::new()
    } else {
        format!("  <key>EnvironmentVariables</key>\n  <dict>\n{variables}  </dict>\n")
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>devserver</string>
    <string>run</string>
    <string>--sidecar</string>
    <string>--bind={ip}</string>
    <string>--port={port}</string>
  </array>
{environment}  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#,
        label = DEVSERVER_LAUNCHD_LABEL,
        exe = xml_escape(&exe.to_string_lossy()),
        ip = addr.ip(),
        port = addr.port(),
        log = xml_escape(&log.to_string_lossy()),
    )
}

/// Minimal XML text escaping for plist `<string>` values (paths).
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The last lines of the agent's log file (bounded and bearer-redacted), for a
/// failure message.
async fn recent_launchd_log() -> String {
    let path = match devserver_log_path() {
        Ok(p) => p,
        Err(e) => return format!("(could not resolve the log path: {e})"),
    };
    crate::devserver_daemon::recent_log_tail(&path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devserver::persisted::{
        devserver_addr_from_persisted_args, launchd_program_arguments,
    };

    #[test]
    fn launch_agent_plist_carries_program_and_keys() {
        let plist = devserver_launch_agent_plist(
            Path::new("/usr/local/bin/chan"),
            "127.0.0.1:8799".parse().unwrap(),
            Path::new("/Users/x/.chan/devserver/devserver.log"),
            None,
            None,
        );
        assert!(plist.contains("<string>app.chan.devserver</string>"));
        assert!(plist.contains("<string>/usr/local/bin/chan</string>"));
        assert!(plist.contains("<string>devserver</string>"));
        assert!(plist.contains("<string>run</string>"));
        assert!(plist.contains("<string>--sidecar</string>"));
        assert!(plist.contains("<string>--bind=127.0.0.1</string>"));
        assert!(plist.contains("<string>--port=8799</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
        assert!(plist.contains("<key>SuccessfulExit</key>"));
        assert!(
            !plist.contains("AbandonProcessGroup"),
            "AbandonProcessGroup must stay OFF so same-pgrp background helpers still reap on bootout"
        );
        assert!(plist.contains("<string>/Users/x/.chan/devserver/devserver.log</string>"));
        // Without CHAN_HOME there is no EnvironmentVariables block.
        assert!(!plist.contains("EnvironmentVariables"));
    }

    #[test]
    fn launch_agent_plist_propagates_chan_home() {
        let plist = devserver_launch_agent_plist(
            Path::new("/usr/local/bin/chan"),
            "127.0.0.1:8799".parse().unwrap(),
            Path::new("/tmp/iso/.chan/devserver/devserver.log"),
            Some("/tmp/iso & home"),
            None,
        );
        assert!(plist.contains("<key>EnvironmentVariables</key>"));
        assert!(plist.contains("<key>CHAN_HOME</key>"));
        // The value is XML-escaped like every other plist string.
        assert!(plist.contains("<string>/tmp/iso &amp; home</string>"));
    }

    #[test]
    fn launch_agent_plist_records_the_install_time_search_path() {
        let addr: SocketAddr = "127.0.0.1:8799".parse().unwrap();
        let plist = devserver_launch_agent_plist(
            Path::new("/usr/local/bin/chan"),
            addr,
            Path::new("/tmp/log"),
            Some("/tmp/iso"),
            Some("/Users/x/.local/bin:/opt/a&b/bin:/usr/bin"),
        );
        assert!(
            plist.contains(
                "  <key>EnvironmentVariables</key>\n  <dict>\n    <key>CHAN_HOME</key>\n    \
                 <string>/tmp/iso</string>\n    <key>PATH</key>\n    \
                 <string>/Users/x/.local/bin:/opt/a&amp;b/bin:/usr/bin</string>\n  </dict>\n"
            ),
            "the plist must record the PATH, XML-escaped, beside CHAN_HOME: {plist}"
        );
        // The environment follows the command, and neither the status line
        // nor the persisted address reads it.
        assert!(
            plist.find("<key>ProgramArguments</key>")
                < plist.find("<key>EnvironmentVariables</key>")
        );
        assert_eq!(
            launchd_program_arguments(&plist).as_deref(),
            Some("/usr/local/bin/chan devserver run --sidecar --bind=127.0.0.1 --port=8799")
        );
        assert_eq!(devserver_addr_from_persisted_args(&plist), Some(addr));
        assert_eq!(
            recorded_launch_agent_search_path(&plist).as_deref(),
            Some("/Users/x/.local/bin:/opt/a&b/bin:/usr/bin")
        );
    }

    #[test]
    fn launch_agent_search_path_follows_the_unit_rule() {
        let plist = |search_path: Option<&str>| {
            devserver_launch_agent_plist(
                Path::new("/usr/local/bin/chan"),
                "127.0.0.1:8799".parse().unwrap(),
                Path::new("/tmp/log"),
                None,
                search_path,
            )
        };
        let installed = plist(Some("/Users/x/.local/bin:/usr/bin"));
        let script = std::ffi::OsStr::new("/usr/bin:/bin:relative:/usr/bin");

        assert_eq!(
            launch_agent_search_path(script, Some(&installed), false).as_deref(),
            Some("/Users/x/.local/bin:/usr/bin"),
            "a render without a terminal must keep the recorded PATH"
        );
        assert_eq!(
            launch_agent_search_path(script, Some(&installed), true).as_deref(),
            Some("/usr/bin:/bin"),
            "a render from a terminal must record its own PATH, filtered like the unit's"
        );
        for installed in [Some(plist(None)), None] {
            assert_eq!(
                launch_agent_search_path(script, installed.as_deref(), false).as_deref(),
                Some("/usr/bin:/bin"),
                "a plist with no recorded PATH must gain one"
            );
        }
        assert_eq!(
            launch_agent_search_path(std::ffi::OsStr::new("::bin:."), Some(&installed), true)
                .as_deref(),
            Some("/Users/x/.local/bin:/usr/bin"),
            "a PATH with no usable entry must not delete the recorded one"
        );
    }

    #[test]
    fn launch_agent_plist_escapes_xml_in_paths() {
        let plist = devserver_launch_agent_plist(
            Path::new("/opt/a & b/chan"),
            "127.0.0.1:1".parse().unwrap(),
            Path::new("/tmp/log"),
            None,
            None,
        );
        assert!(plist.contains("/opt/a &amp; b/chan"));
        assert!(!plist.contains("a & b/chan"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_force_kill_refuses_before_bootout_and_keeps_installed_plist() {
        use std::os::unix::process::ExitStatusExt;
        let failed = || async {
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(1 << 8),
                stdout: Vec::new(),
                stderr: b"Operation not permitted\n".to_vec(),
            })
        };
        let err = ensure_force_kill_before_bootout(
            "gui/501/app.chan.devserver",
            Some(std::process::id()),
            failed,
            || async { LaunchdActivity::Active(Some(std::process::id())) },
            Duration::from_millis(100),
        )
        .await
        .expect_err("failed launchctl kill must refuse before bootout");
        assert!(err.to_string().contains("refusing to fall through"));

        // An explicitly absent service (exit 113 / Could not find service) is
        // already dead and safe to proceed.
        let absent = || async {
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(113 << 8),
                stdout: Vec::new(),
                stderr: b"Could not find service\n".to_vec(),
            })
        };
        ensure_force_kill_before_bootout(
            "gui/501/app.chan.devserver",
            Some(std::process::id()),
            absent,
            || async { LaunchdActivity::Inactive },
            Duration::from_millis(100),
        )
        .await
        .expect("already-absent service clears gate");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn warm_restart_respawn_loop_refuses_failed_second_kill_indeterminate_and_active_none() {
        use std::os::unix::process::ExitStatusExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let addr: SocketAddr = "127.0.0.1:18799".parse().unwrap();

        // 1. First SIGKILL succeeds, KeepAlive respawns a fresh PID, and the
        //    second SIGKILL fails -> must refuse before bootout.
        let probe_seq = AtomicUsize::new(0);
        let kill_seq = AtomicUsize::new(0);
        let err = ensure_launchd_inactive_before_bootout(
            "gui/501/app.chan.devserver",
            Some(addr),
            true,
            || {
                let n = probe_seq.fetch_add(1, Ordering::SeqCst);
                async move {
                    match n {
                        0 => LaunchdActivity::Active(Some(999_991)),
                        1 => LaunchdActivity::Active(Some(999_992)),
                        _ => LaunchdActivity::Active(Some(999_992)),
                    }
                }
            },
            |_| async { ShutdownRequestOutcome::Failed("timed out".into()) },
            |_, _| async { false },
            || {
                let n = kill_seq.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        Ok(std::process::Output {
                            status: std::process::ExitStatus::from_raw(0),
                            stdout: Vec::new(),
                            stderr: Vec::new(),
                        })
                    } else {
                        Ok(std::process::Output {
                            status: std::process::ExitStatus::from_raw(1 << 8),
                            stdout: Vec::new(),
                            stderr: b"Operation not permitted\n".to_vec(),
                        })
                    }
                }
            },
            Duration::from_millis(50),
            Duration::from_millis(100),
            Duration::from_millis(200),
            4,
        )
        .await
        .expect_err("failed second SIGKILL on KeepAlive respawn must refuse");
        assert!(err.to_string().contains("refusing to fall through"));

        // 2. Indeterminate probe refuses even with --force.
        let err_ind = ensure_launchd_inactive_before_bootout(
            "gui/501/app.chan.devserver",
            Some(addr),
            true,
            || async { LaunchdActivity::Indeterminate("launchctl timeout".into()) },
            |_| async { ShutdownRequestOutcome::Accepted },
            |_, _| async { true },
            || async {
                Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            },
            Duration::from_millis(50),
            Duration::from_millis(100),
            Duration::from_millis(200),
            4,
        )
        .await
        .expect_err("Indeterminate probe must fail closed before bootout");
        assert!(err_ind.to_string().contains("refusing to fall through"));

        // 3. Active(None) refuses even with --force.
        let err_none = ensure_launchd_inactive_before_bootout(
            "gui/501/app.chan.devserver",
            Some(addr),
            true,
            || async { LaunchdActivity::Active(None) },
            |_| async { ShutdownRequestOutcome::Accepted },
            |_, _| async { true },
            || async {
                Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            },
            Duration::from_millis(50),
            Duration::from_millis(100),
            Duration::from_millis(200),
            4,
        )
        .await
        .expect_err("Active(None) must fail closed before bootout");
        assert!(err_none.to_string().contains("without a reported PID"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn warm_restart_waits_for_acknowledged_pid_departure_without_reposting() {
        use std::os::unix::process::ExitStatusExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let addr: SocketAddr = "127.0.0.1:41998".parse().unwrap();
        let probe_calls = AtomicUsize::new(0);
        let post_calls = AtomicUsize::new(0);
        let kill_calls = AtomicUsize::new(0);

        ensure_launchd_inactive_before_bootout(
            "gui/501/app.chan.devserver",
            Some(addr),
            false,
            || {
                let n = probe_calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    match n {
                        0 | 1 => LaunchdActivity::Active(Some(1)),
                        _ => LaunchdActivity::Inactive,
                    }
                }
            },
            |_| {
                let n = post_calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        ShutdownRequestOutcome::Accepted
                    } else {
                        ShutdownRequestOutcome::Failed("connection refused".into())
                    }
                }
            },
            |_, _| async { true },
            || {
                kill_calls.fetch_add(1, Ordering::SeqCst);
                async {
                    Ok(std::process::Output {
                        status: std::process::ExitStatus::from_raw(0),
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    })
                }
            },
            Duration::from_millis(50),
            Duration::from_millis(100),
            Duration::from_secs(2),
            4,
        )
        .await
        .expect("acknowledged PID sealing after health drop must not re-POST or fail");

        assert_eq!(post_calls.load(Ordering::SeqCst), 1);
        assert_eq!(kill_calls.load(Ordering::SeqCst), 0);
        assert_eq!(probe_calls.load(Ordering::SeqCst), 3);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn launchd_stop_runs_disable_before_bootout() {
        use std::os::unix::process::ExitStatusExt;
        use std::sync::{Arc, Mutex};

        let calls: Arc<Mutex<Vec<(&'static str, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let output =
            run_launchd_disable_and_bootout("gui/501/app.chan.devserver", move |verb, svc| {
                let recorded = recorded.clone();
                async move {
                    recorded.lock().unwrap().push((verb, svc));
                    Ok(std::process::Output {
                        status: std::process::ExitStatus::from_raw(0),
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    })
                }
            })
            .await
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                ("disable", "gui/501/app.chan.devserver".to_string()),
                ("bootout", "gui/501/app.chan.devserver".to_string()),
            ]
        );
    }
}

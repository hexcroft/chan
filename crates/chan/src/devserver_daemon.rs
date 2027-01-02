//! The `--service=chan` self-managed daemon: a cross-OS background devserver
//! guarded by a single-instance pidfile + flock ([`chan_workspace::daemon_lock`]).
//! It is the portable service backend where there is no OS supervisor, and the
//! explicit portable choice everywhere.
//!
//! Live records use Linux flock-owner corroboration when available and lock
//! contention plus process identity otherwise. The proc owner is the pid that
//! took the flock, not a process pinned through later signalling. An invisible
//! pid namespace owner falls back; an inherited description can retain an
//! exited taker's number in the init namespace through fork-to-exec. Separate
//! reads and signals cannot eliminate those windows.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use chan_workspace::daemon_lock::{
    corroborate_daemon_record, daemon_lock_held, read_daemon_record, DaemonAcquire, DaemonLock,
    DaemonRecord, DaemonRecordMethod,
};
use chan_workspace::home_writer_guard::HomeWriterGuard;

const START_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
/// Grace window for `POST /api/devserver/shutdown` before escalating to an OS
/// terminate signal. Upgraded WebSockets leave axum's HTTP drain at upgrade;
/// this budget covers tenant teardown, extension shutdown grace, transfer
/// release, and plain HTTP request drain.
const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// Dedicated release window granted after signalling a daemon so an escalation
/// near `STOP_TIMEOUT` (or after a slow HTTP shutdown probe) still polls for
/// `daemon.lock` release instead of bailing on the same tick.
const SIGNAL_STOP_GRACE: Duration = Duration::from_secs(5);
/// Upper bound the caller waits for a detached `__restart-devserver` helper
/// (stop or launchd unload budget + post-signal grace + start/health + headroom).
const RESTART_TIMEOUT: Duration = Duration::from_secs(50);
/// Bound on bytes read from the tail of `devserver.log` when surfacing failure
/// diagnostics.
const MAX_LOG_TAIL_BYTES: u64 = 64 * 1024;
/// Additional caller-session variables to scrub alongside
/// [`chan_server::CHAN_SPAWN_ENV_KEYS`] so restarted daemons do not inherit
/// terminal-specific identity.
const EXTRA_SCRUB_ENV_KEYS: [&str; 2] = ["CHAN_AGENT", "CHAN_DESKTOP_HANDOFF"];

/// `~/.chan/devserver/daemon.lock`, routed through `CHAN_HOME`.
fn daemon_lock_path() -> PathBuf {
    chan_workspace::paths::config_dir()
        .join("devserver")
        .join("daemon.lock")
}

/// `~/.chan/devserver/daemon.json`, routed through `CHAN_HOME`.
fn daemon_record_path() -> PathBuf {
    chan_workspace::paths::config_dir()
        .join("devserver")
        .join("daemon.json")
}

/// Address the daemon recorded when it became ready, when parseable.
fn recorded_daemon_addr(record: &DaemonRecord) -> Option<SocketAddr> {
    record.addr.parse().ok()
}

/// `chan devserver start --service=chan`: start the background daemon and return.
/// Idempotent when the same daemon is already running on the requested address.
pub async fn run_devserver_as_chan(
    writer: HomeWriterGuard,
    addr: SocketAddr,
    force: bool,
    verbose: bool,
    tunnel: Option<chan_server::DevserverTunnel>,
) -> Result<()> {
    start_devserver_chan(writer, addr, force, verbose, tunnel)
        .await
        .map(|_| ())
}

/// `chan devserver start --service=chan`: start the background daemon and return.
pub async fn start_devserver_chan(
    writer: HomeWriterGuard,
    addr: SocketAddr,
    force: bool,
    verbose: bool,
    tunnel: Option<chan_server::DevserverTunnel>,
) -> Result<DaemonRecord> {
    let lock_path = daemon_lock_path();
    let record_path = daemon_record_path();
    let log_path = crate::devserver::persisted::devserver_log_path()?;
    if verbose {
        print_daemon_paths(&lock_path, &record_path, &log_path);
    }

    if force {
        stop_live_daemon(&lock_path, &record_path, STOP_TIMEOUT).await?;
    }

    if let Some(record) =
        wait_for_start_slot(&lock_path, &record_path, Duration::from_secs(2)).await?
    {
        return attach_existing(record, addr, &log_path).await;
    }

    clear_stale_record(&lock_path, &record_path);
    let mut child = spawn_daemon_child(writer, addr, tunnel, &log_path)?;
    let record =
        wait_for_spawned_daemon(&mut child, addr, &lock_path, &record_path, &log_path).await?;
    crate::devserver::management::emit_devserver_token_marker(
        recorded_daemon_addr(&record),
        crate::devserver::management::DEVSERVER_TOKEN_WAIT,
    )
    .await?;
    eprintln!(
        "chan devserver: started the self-managed daemon (pid {}) on {}.",
        record.pid, record.addr
    );
    Ok(record)
}

/// `chan devserver restart --service=chan`: spawn a detached restart helper
/// before signalling the live daemon so invoking `restart` from inside a
/// chan-hosted terminal completes even if the caller's PTY closes mid-stop.
pub async fn restart_devserver_chan(
    writer: HomeWriterGuard,
    addr: SocketAddr,
    force: bool,
    kill_sessions: bool,
    verbose: bool,
    tunnel: Option<chan_server::DevserverTunnel>,
) -> Result<()> {
    let lock_path = daemon_lock_path();
    let record_path = daemon_record_path();
    let log_path = crate::devserver::persisted::devserver_log_path()?;
    if verbose {
        print_daemon_paths(&lock_path, &record_path, &log_path);
    }
    let mut child = spawn_restart_child(
        writer,
        crate::cli::RestartBackend::Chan,
        addr,
        None,
        force,
        kill_sessions,
        tunnel,
        &log_path,
    )?;
    wait_for_restart_child(&mut child, &log_path, RESTART_TIMEOUT).await?;
    let record = wait_for_daemon_ready(
        addr,
        &lock_path,
        &record_path,
        &log_path,
        Duration::from_secs(5),
    )
    .await?;
    crate::devserver::management::emit_devserver_token_marker(
        recorded_daemon_addr(&record),
        crate::devserver::management::DEVSERVER_TOKEN_WAIT,
    )
    .await?;
    eprintln!(
        "chan devserver: restarted the self-managed daemon (pid {}) on {}.",
        record.pid, record.addr
    );
    Ok(())
}

/// Hidden detached child command (`chan __restart-devserver --backend=chan`):
/// stops any live daemon and starts a fresh background daemon. Runs detached
/// from the caller's terminal and logs to `devserver.log`.
///
/// Consumes `force` ONCE during the stop phase: `start_devserver_chan`
/// is always called with `force = false` afterwards so a newly-raced
/// replacement daemon cannot be double-stopped.
pub async fn run_devserver_restart_child(
    writer: HomeWriterGuard,
    addr: SocketAddr,
    force: bool,
    kill_sessions: bool,
    tunnel: Option<chan_server::DevserverTunnel>,
) -> Result<()> {
    let lock_path = daemon_lock_path();
    let record_path = daemon_record_path();
    let mode = if kill_sessions {
        StopMode::Destructive
    } else {
        StopMode::WarmRestart { force }
    };
    stop_daemon_with_mode(&lock_path, &record_path, STOP_TIMEOUT, mode).await?;
    // `--force` was already consumed by `stop_daemon_with_mode` above.
    let record = start_devserver_chan(writer, addr, false, false, tunnel).await?;
    eprintln!(
        "chan devserver: restarted the self-managed daemon (pid {}) on {}.",
        record.pid, record.addr
    );
    Ok(())
}

/// Spawn the detached `__restart-devserver --backend=launchd` helper and wait
/// for it to finish reloading the LaunchAgent. Drops `writer` before spawning
/// so the reloaded agent can acquire its own shared home guard.
pub(crate) async fn run_detached_launchd_restart(
    writer: HomeWriterGuard,
    addr: SocketAddr,
    old_addr: Option<SocketAddr>,
    force: bool,
    kill_sessions: bool,
) -> Result<()> {
    let log_path = crate::devserver::persisted::devserver_log_path()?;
    let mut child = spawn_restart_child(
        writer,
        crate::cli::RestartBackend::Launchd,
        addr,
        old_addr,
        force,
        kill_sessions,
        None,
        &log_path,
    )?;
    wait_for_restart_child(&mut child, &log_path, RESTART_TIMEOUT).await
}

/// `chan devserver join --service=chan`: start the background daemon if needed, then attach
/// as a watchdog until interrupted. Ctrl-C detaches and leaves the daemon alive.
pub async fn join_devserver_chan(
    writer: HomeWriterGuard,
    addr: SocketAddr,
    force: bool,
    verbose: bool,
    tunnel: Option<chan_server::DevserverTunnel>,
) -> Result<()> {
    let record = start_devserver_chan(writer, addr, force, verbose, tunnel).await?;
    watchdog(record).await
}

/// Hidden child command. This process owns the daemon lock and foreground
/// devserver; its parent owns detaching, log redirection, and readiness waits.
pub async fn run_devserver_daemon_child(
    writer: HomeWriterGuard,
    addr: SocketAddr,
    tunnel: Option<chan_server::DevserverTunnel>,
) -> Result<()> {
    let lock_path = daemon_lock_path();
    let record_path = daemon_record_path();
    match DaemonLock::acquire(&lock_path, &record_path, &addr.to_string(), false)
        .map_err(|e| anyhow::anyhow!("acquiring the devserver daemon lock: {e}"))?
    {
        DaemonAcquire::Daemon(guard) => serve_as_daemon(&writer, guard, addr, tunnel).await,
        DaemonAcquire::Running(record) => anyhow::bail!(
            "chan devserver: a self-managed daemon is already running on {} (pid {}).",
            record.addr,
            record.pid
        ),
    }
}

/// `chan devserver stop --service=chan`: terminate the running daemon and clear stale pidfiles.
pub async fn stop_devserver_chan(verbose: bool) -> Result<()> {
    let lock_path = daemon_lock_path();
    let record_path = daemon_record_path();
    if verbose {
        let log_path = crate::devserver::persisted::devserver_log_path()?;
        print_daemon_paths(&lock_path, &record_path, &log_path);
    }

    let prior = read_daemon_record(&record_path);
    match stop_daemon(&lock_path, &record_path, STOP_TIMEOUT).await? {
        Some(pid) => eprintln!(
            "chan devserver: stopped the self-managed daemon (pid {pid})."
        ),
        None => match prior {
            Some(record) if !record_path.exists() => eprintln!(
                "chan devserver: no self-managed daemon is running (cleared a stale pidfile for pid {}).",
                record.pid
            ),
            _ => eprintln!("chan devserver: no self-managed daemon is running."),
        },
    }
    Ok(())
}

/// `chan devserver status --service=chan`: report whether the background daemon is running.
pub fn status_devserver_chan(verbose: bool, show_url: bool) -> Result<()> {
    let lock_path = daemon_lock_path();
    let record_path = daemon_record_path();
    let log_path = crate::devserver::persisted::devserver_log_path()?;
    if verbose {
        print_daemon_paths(&lock_path, &record_path, &log_path);
    }
    match read_daemon_record(&record_path) {
        Some(r) if live_record(&lock_path, &r) => {
            let state = format!(
                "chan devserver (chan): running -- pid {}, bind {}, since {}",
                r.pid, r.addr, r.started_at
            );
            let addr = r.addr.parse::<SocketAddr>().ok();
            let command = addr.map(|addr| {
                format!(
                    "chan devserver start --service=chan --bind={} --port={}",
                    addr.ip(),
                    addr.port()
                )
            });
            let token = chan_server::persisted_devserver_token();
            let token_path = chan_workspace::paths::config_dir().join("devserver/config.json");
            print!(
                "{}",
                crate::devserver::devserver_status_text(crate::devserver::DevserverStatus {
                    state: &state,
                    running: true,
                    command: command.as_deref(),
                    log: Some(&log_path),
                    addr,
                    token: token.as_deref(),
                    token_path: &token_path,
                    show_url,
                })
            );
        }
        Some(r) if clear_stale_record(&lock_path, &record_path) => {
            println!(
                "chan devserver (chan): not running (cleared a stale pidfile for pid {}).",
                r.pid
            );
        }
        _ => println!("chan devserver (chan): not running."),
    }
    Ok(())
}

/// The pid of a live self-managed devserver daemon under this `CHAN_HOME`,
/// or `None`. A stale record (dead pid or a released lock) counts as not
/// running and is left for `stop`/`status` to clear. The desktop asks this
/// before a Windows self-update: the daemon runs from the install's own
/// `chan.exe`, which the installer cannot overwrite while it is mapped.
pub fn self_managed_devserver_pid() -> Option<u32> {
    let record = read_daemon_record(&daemon_record_path())?;
    live_record(&daemon_lock_path(), &record).then_some(record.pid)
}

/// Scan live detached `__pty-shim` sidecar processes under this `CHAN_HOME`
/// (from `sidecar-restart.json` plus any discovered live endpoints matching
/// this home's `library_id`). Windows self-update checks both discovered PIDs
/// and `incomplete_reason` alongside [`self_managed_devserver_pid`] because
/// surviving or unprobeable sidecars may map `chan.exe` / `chan-desktop.exe`.
pub fn self_managed_live_shim_scan() -> chan_server::LiveSidecarScan {
    chan_server::scan_live_sidecar_shims(&chan_workspace::paths::config_dir())
}

/// The address the running (or last crashed) self-managed daemon recorded.
pub fn persisted_devserver_addr_chan() -> Option<SocketAddr> {
    read_daemon_record(&daemon_record_path())?.addr.parse().ok()
}

async fn attach_existing(
    record: DaemonRecord,
    requested: SocketAddr,
    log_path: &Path,
) -> Result<DaemonRecord> {
    if record.addr != requested.to_string() {
        anyhow::bail!(
            "chan devserver: a self-managed daemon is already running on {} \
             (pid {}); requested {requested}. To rebind, use chan devserver restart \
             --service=chan with the options it was started with (including tunnel \
             options), setting --bind {} and --port {}. Use chan devserver stop \
             --service=chan to stop it, or retry with --force to replace it.",
            record.addr,
            record.pid,
            requested.ip(),
            requested.port()
        );
    }
    wait_for_daemon_ready(
        requested,
        &daemon_lock_path(),
        &daemon_record_path(),
        log_path,
        Duration::from_secs(5),
    )
    .await?;
    crate::devserver::management::emit_devserver_token_marker(
        recorded_daemon_addr(&record),
        crate::devserver::management::DEVSERVER_TOKEN_WAIT,
    )
    .await?;
    eprintln!(
        "chan devserver: the self-managed daemon is already running (pid {}) on {}.",
        record.pid, record.addr
    );
    Ok(record)
}

async fn serve_as_daemon(
    writer: &HomeWriterGuard,
    guard: DaemonLock,
    addr: SocketAddr,
    tunnel: Option<chan_server::DevserverTunnel>,
) -> Result<()> {
    eprintln!("chan devserver: self-managed daemon running in the background (bind={addr}).");
    let sidecar = crate::devserver::foreground::sidecar_config_for_supervised();
    let result =
        crate::devserver::foreground::run_devserver_foreground(writer, addr, tunnel, true, sidecar)
            .await;
    drop(guard);
    result
}

fn spawn_daemon_child(
    writer: HomeWriterGuard,
    addr: SocketAddr,
    tunnel: Option<chan_server::DevserverTunnel>,
    log_path: &Path,
) -> Result<Child> {
    #[cfg(test)]
    if let Some(result) = lifecycle_tests::spawn() {
        return result;
    }
    let exe = crate::devserver::relaunch::resolve_relaunchable_exe()?;
    let home = DaemonHome::of_this_process()?;
    let (stdout, stderr) = open_daemon_log(log_path)?;
    let mut cmd = daemon_command(&exe, addr, tunnel, &home, std::env::vars_os());
    cmd.stdout(Stdio::from(stdout)).stderr(Stdio::from(stderr));
    detach_command(&mut cmd);
    drop(writer);
    chan_workspace::daemon_lock::spawn_without_inheriting_stdio(&mut cmd)
        .with_context(|| format!("spawning `{}` __devserver-daemon", exe.display()))
}

#[allow(clippy::too_many_arguments)]
fn spawn_restart_child(
    writer: HomeWriterGuard,
    backend: crate::cli::RestartBackend,
    addr: SocketAddr,
    old_addr: Option<SocketAddr>,
    force: bool,
    kill_sessions: bool,
    tunnel: Option<chan_server::DevserverTunnel>,
    log_path: &Path,
) -> Result<Child> {
    #[cfg(test)]
    if let Some(result) = lifecycle_tests::spawn_restart() {
        return result;
    }
    let exe = crate::devserver::relaunch::resolve_relaunchable_exe()?;
    let home = DaemonHome::of_this_process()?;
    let (stdout, stderr) = open_daemon_log(log_path)?;
    let mut cmd = restarter_command(
        &exe,
        backend,
        addr,
        old_addr,
        force,
        kill_sessions,
        tunnel,
        &home,
        std::env::vars_os(),
    );
    cmd.stdout(Stdio::from(stdout)).stderr(Stdio::from(stderr));
    detach_command(&mut cmd);
    drop(writer);
    chan_workspace::daemon_lock::spawn_without_inheriting_stdio(&mut cmd)
        .with_context(|| format!("spawning `{}` __restart-devserver", exe.display()))
}

async fn wait_for_restart_child(
    child: &mut Child,
    log_path: &Path,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().context("checking restart helper status")? {
            if status.success() {
                return Ok(());
            }
            anyhow::bail!(
                "chan devserver: detached restart helper failed ({status}).\n{}",
                recent_log_tail(log_path)
            );
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "chan devserver: detached restart helper did not finish within {}s \
                 (it may still finish in the background).\n{}",
                timeout.as_secs(),
                recent_log_tail(log_path)
            );
        }
        tokio::time::sleep(
            Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
        )
        .await;
    }
}

/// The chan home the detached daemon runs in, and whether the daemon has to
/// be handed it as `CHAN_HOME` to resolve the home its parent waits on.
#[derive(Debug)]
struct DaemonHome {
    /// The parent's resolved chan home, absolute: the daemon's working
    /// directory, so it keeps no directory of the user's busy.
    dir: PathBuf,
    /// Set when the parent has a `CHAN_HOME` override, which the daemon gets
    /// as the absolute `dir` because a relative one would resolve against
    /// the daemon's own directory, or when no home resolves, where the
    /// fallback makes a fresh directory per process. A daemon whose home
    /// resolves finds `dir` from any directory, and a `CHAN_HOME` it did not
    /// need would read as an override to every terminal it spawns.
    hand_over: bool,
}

impl DaemonHome {
    /// This process's chan home, as the daemon it starts should get it.
    fn of_this_process() -> Result<Self> {
        let resolved = chan_workspace::paths::config_dir();
        let parent_dir = if resolved.is_absolute() {
            PathBuf::new()
        } else {
            std::env::current_dir()
                .context("reading the working directory a relative CHAN_HOME names")?
        };
        let has_override = std::env::var_os("CHAN_HOME").is_some_and(|value| !value.is_empty());
        // With no override, `local_bin_dir` has no base exactly when no home
        // resolves, the case in which `config_dir` falls back.
        let home_resolves = chan_workspace::paths::local_bin_dir().is_some();
        Ok(Self::from_parts(
            &parent_dir,
            &resolved,
            has_override,
            home_resolves,
        ))
    }

    /// `resolved`, the parent's chan home, made absolute against
    /// `parent_dir`, the parent's working directory.
    fn from_parts(
        parent_dir: &Path,
        resolved: &Path,
        has_override: bool,
        home_resolves: bool,
    ) -> Self {
        Self {
            dir: parent_dir.join(resolved),
            hand_over: has_override || !home_resolves,
        }
    }
}

/// Strip inherited terminal-session variables so a daemon or detached restart
/// helper launched from inside a chan-hosted terminal does not carry stale tab,
/// socket, or MCP identity into the restarted server or its future terminals.
/// `CHAN_HOME` and `CHAN_TUNNEL_*` are preserved and managed separately.
fn scrub_terminal_session_env(cmd: &mut Command) {
    for key in chan_server::CHAN_SPAWN_ENV_KEYS
        .iter()
        .chain(EXTRA_SCRUB_ENV_KEYS.iter())
    {
        cmd.env_remove(key);
    }
}

/// Apply tunnel flags and environment variables consistently to both the
/// background daemon child and the detached restart helper.
fn apply_tunnel_args(cmd: &mut Command, tunnel: Option<chan_server::DevserverTunnel>) {
    match tunnel {
        Some(tunnel) => {
            cmd.arg(format!("--tunnel-url={}", tunnel.tunnel_url));
            // The resolved display name is not a secret; it rides argv
            // (no shell in between, so spaces survive). Only the token
            // stays env-only.
            cmd.arg(format!("--tunnel-devserver-name={}", tunnel.name));
            // The WireGuard file path or gateway origin is not a secret either;
            // only the key contents and PAT are. Clear the opposite env var so
            // an inherited CHAN_TUNNEL_* never leaks into the daemon child.
            match &tunnel.wireguard {
                Some(chan_server::DevserverWireguard::File { path, .. }) => {
                    let mut arg = std::ffi::OsString::from("--tunnel-wireguard=");
                    arg.push(path);
                    cmd.arg(arg);
                    cmd.env_remove("CHAN_TUNNEL_GATEWAY");
                }
                Some(chan_server::DevserverWireguard::Enrolled(enrolled)) => {
                    cmd.arg(format!("--tunnel-gateway={}", enrolled.gateway_origin));
                    cmd.env_remove("CHAN_TUNNEL_WIREGUARD");
                }
                None => {
                    cmd.env_remove("CHAN_TUNNEL_WIREGUARD");
                    cmd.env_remove("CHAN_TUNNEL_GATEWAY");
                }
            }
            cmd.env("CHAN_TUNNEL_TOKEN", tunnel.token);
        }
        None => {
            cmd.env_remove("CHAN_TUNNEL_TOKEN");
            cmd.env_remove("CHAN_TUNNEL_URL");
            cmd.env_remove("CHAN_TUNNEL_WIREGUARD");
            cmd.env_remove("CHAN_TUNNEL_GATEWAY");
        }
    }
}

/// The `__devserver-daemon` command `exe` runs for a daemon bound to `addr`
/// in `home`, without its output files and before it is detached. From an
/// AppImage `exe` is the `chan` wrapper, which starts the AppImage again, so
/// the daemon is handed the environment the user had rather than `parent`,
/// this process's, whose search paths name this process's mount
/// ([`chan_server::hand_appimage_host_env`]).
fn daemon_command(
    exe: &Path,
    addr: SocketAddr,
    tunnel: Option<chan_server::DevserverTunnel>,
    home: &DaemonHome,
    parent: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Command {
    let mut cmd = Command::new(exe);
    chan_server::hand_appimage_host_env(&mut cmd, parent);
    scrub_terminal_session_env(&mut cmd);
    cmd.arg("__devserver-daemon")
        .arg(format!("--bind={}", addr.ip()))
        .arg(format!("--port={}", addr.port()))
        .stdin(Stdio::null())
        .current_dir(&home.dir);
    if home.hand_over {
        cmd.env("CHAN_HOME", &home.dir);
    }
    apply_tunnel_args(&mut cmd, tunnel);
    cmd
}

/// The `__restart-devserver` detached helper command `exe` runs to bounce
/// `backend` on `addr` in `home`, without its output files and before it is
/// detached.
#[allow(clippy::too_many_arguments)]
fn restarter_command(
    exe: &Path,
    backend: crate::cli::RestartBackend,
    addr: SocketAddr,
    old_addr: Option<SocketAddr>,
    force: bool,
    kill_sessions: bool,
    tunnel: Option<chan_server::DevserverTunnel>,
    home: &DaemonHome,
    parent: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Command {
    let mut cmd = Command::new(exe);
    chan_server::hand_appimage_host_env(&mut cmd, parent);
    scrub_terminal_session_env(&mut cmd);
    let backend_name = match backend {
        crate::cli::RestartBackend::Chan => "chan",
        crate::cli::RestartBackend::Launchd => "launchd",
    };
    cmd.arg("__restart-devserver")
        .arg(format!("--backend={backend_name}"))
        .arg(format!("--bind={}", addr.ip()))
        .arg(format!("--port={}", addr.port()))
        .stdin(Stdio::null())
        .current_dir(&home.dir);
    if force {
        cmd.arg("--force");
    }
    if kill_sessions {
        cmd.arg("--kill-sessions");
    }
    if let Some(old_addr) = old_addr {
        cmd.arg(format!("--old-addr={old_addr}"));
    }
    if home.hand_over {
        cmd.env("CHAN_HOME", &home.dir);
    }
    apply_tunnel_args(&mut cmd, tunnel);
    cmd
}

/// Open `devserver.log` for the daemon child's stdout and stderr.
///
/// The child prints the tokened launch URL and the `CHAN_DEVSERVER_TOKEN=`
/// marker on every ready, so this file holds the same bearer the token store
/// keeps at 0600. Create it 0600 rather than at the process umask, and narrow
/// a log left behind by an earlier start before appending to it.
fn open_daemon_log(log_path: &Path) -> Result<(File, File)> {
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    restrict_existing_log(log_path)?;
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    set_owner_only_create_mode(&mut options);
    let stdout = options
        .open(log_path)
        .with_context(|| format!("opening {}", log_path.display()))?;
    let stderr = stdout
        .try_clone()
        .with_context(|| format!("cloning {}", log_path.display()))?;
    Ok((stdout, stderr))
}

/// `mode` applies only when the open creates the file, and by the second
/// `chan devserver start` the log always exists, so the reused file needs its
/// own chmod. Skips anything that is not a regular file: the open would refuse
/// it or follow it elsewhere, and neither is this function's to repair.
#[cfg(unix)]
fn restrict_existing_log(log_path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let Ok(meta) = std::fs::symlink_metadata(log_path) else {
        return Ok(());
    };
    if !meta.is_file() || meta.permissions().mode() & 0o777 == 0o600 {
        return Ok(());
    }
    std::fs::set_permissions(log_path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod 600 {}", log_path.display()))
}

#[cfg(not(unix))]
fn restrict_existing_log(_log_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_owner_only_create_mode(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;

    options.mode(0o600);
}

#[cfg(not(unix))]
fn set_owner_only_create_mode(_options: &mut OpenOptions) {}

#[cfg(unix)]
fn detach_command(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: this runs in the child after fork and before exec. setsid is a
    // single syscall that detaches the daemon from the launching terminal.
    unsafe {
        cmd.pre_exec(|| {
            rustix::process::setsid()
                .map(|_| ())
                .map_err(|e| std::io::Error::from_raw_os_error(e.raw_os_error()))
        });
    }
}

#[cfg(windows)]
fn detach_command(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
}

#[cfg(not(any(unix, windows)))]
fn detach_command(_cmd: &mut Command) {}

async fn wait_for_spawned_daemon(
    child: &mut Child,
    addr: SocketAddr,
    lock_path: &Path,
    record_path: &Path,
    log_path: &Path,
) -> Result<DaemonRecord> {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().context("checking daemon child status")? {
            anyhow::bail!(
                "chan devserver: daemon child exited before readiness ({status}).\n{}",
                recent_log_tail(log_path)
            );
        }
        if let Some(record) = ready_record(addr, lock_path, record_path).await? {
            return Ok(record);
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "chan devserver: daemon did not become ready within 15s.\n{}",
                recent_log_tail(log_path)
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_for_daemon_ready(
    addr: SocketAddr,
    lock_path: &Path,
    record_path: &Path,
    log_path: &Path,
    timeout: Duration,
) -> Result<DaemonRecord> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(record) = ready_record(addr, lock_path, record_path).await? {
            return Ok(record);
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "chan devserver: daemon pidfile exists but health did not become ready.\n{}",
                recent_log_tail(log_path)
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn ready_record(
    addr: SocketAddr,
    lock_path: &Path,
    record_path: &Path,
) -> Result<Option<DaemonRecord>> {
    let Some(record) = live_daemon_record(lock_path, record_path) else {
        return Ok(None);
    };
    if record.addr != addr.to_string() {
        anyhow::bail!(
            "chan devserver: daemon pidfile reports {}, expected {addr}.",
            record.addr
        );
    }
    let client = crate::http_client::local_devserver(Duration::from_secs(2))?;
    let url = format!("http://{addr}/api/health");
    // Startup polls loop at 100ms under their own deadline; the short cap
    // keeps one hung probe from eating the whole readiness budget.
    if crate::devserver::management::health_ok(&client, &url, Duration::from_secs(2)).await {
        Ok(Some(record))
    } else {
        Ok(None)
    }
}

// An unrecorded holder can be starting or exiting, so both the lock and
// its identity determine whether a new daemon may be started.
async fn wait_for_start_slot(
    lock_path: &Path,
    record_path: &Path,
    timeout: Duration,
) -> Result<Option<DaemonRecord>> {
    #[cfg(test)]
    let timeout = lifecycle_tests::timeout(timeout);
    let deadline = Instant::now() + timeout;
    loop {
        // Probe before the deadline check so release on the last turn wins.
        if !daemon_lock_held(lock_path) {
            return Ok(None);
        }
        if let Some(record) = live_daemon_record(lock_path, record_path) {
            return Ok(Some(record));
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "chan devserver: a self-managed daemon is starting but has not written \
                 its pidfile yet. Retry shortly, or use --force if it is wedged."
            );
        }
        tokio::time::sleep(
            Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())),
        )
        .await;
    }
}

fn live_daemon_record(lock_path: &Path, record_path: &Path) -> Option<DaemonRecord> {
    let record = read_daemon_record(record_path)?;
    live_record(lock_path, &record).then_some(record)
}

fn live_record(lock_path: &Path, record: &DaemonRecord) -> bool {
    let check = corroborate_daemon_record(lock_path, record);
    let (holder_pid, reason) = match check.method {
        DaemonRecordMethod::LinuxProcLocks { holder_pid } => (Some(holder_pid), None),
        DaemonRecordMethod::TwoFacts { reason } => (None, Some(reason)),
    };
    tracing::debug!(
        method = ?check.method, ?reason, recorded_pid = record.pid, ?holder_pid,
        lock_path = %lock_path.display(), live = check.live, "daemon record corroboration"
    );
    check.live
}

fn clear_stale_record(lock_path: &Path, record_path: &Path) -> bool {
    let Some(home) = record_path.parent().and_then(Path::parent) else {
        return false;
    };
    HomeWriterGuard::with_compatible_home_in(home, || {
        read_daemon_record(record_path).is_some_and(|record| {
            !live_record(lock_path, &record) && std::fs::remove_file(record_path).is_ok()
        })
    })
    .unwrap_or(false)
}

async fn stop_live_daemon(lock_path: &Path, record_path: &Path, timeout: Duration) -> Result<()> {
    stop_daemon(lock_path, record_path, timeout)
        .await
        .map(|_| ())
}

fn same_daemon_identity(a: &DaemonRecord, b: &DaemonRecord) -> bool {
    a.pid == b.pid && a.creation_time == b.creation_time && a.started_at == b.started_at
}

fn replaced_by_other_daemon(record_path: &Path, target: &DaemonRecord) -> bool {
    read_daemon_record(record_path).is_some_and(|current| !same_daemon_identity(&current, target))
}

#[derive(Clone, Debug)]
enum StopAttempt {
    Pending,
    Graceful {
        record: DaemonRecord,
        escalate_at: Instant,
    },
    Signalled {
        record: DaemonRecord,
        deadline: Instant,
    },
}

impl StopAttempt {
    fn pid(&self) -> Option<u32> {
        match self {
            Self::Pending => None,
            Self::Graceful { record, .. } | Self::Signalled { record, .. } => Some(record.pid),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopMode {
    /// Warm restart: sends `POST /api/devserver/shutdown` with
    /// `{"preserve_sessions": true}`. If unacknowledged and `force == false`,
    /// fails safely without sending an OS signal; if `force == true`,
    /// escalates to crash-grade kill (`SIGKILL` / `TerminateProcess`) so the
    /// replacement devserver can adopt live sidecars.
    WarmRestart { force: bool },
    /// Destructive stop or `--kill-sessions` restart: requests destructive
    /// shutdown first (so a hosted-terminal caller lets server-side drain
    /// complete instead of killing itself before shutdown), escalates if
    /// needed, and sweeps orphaned sidecars if the daemon was absent or
    /// could not confirm teardown.
    Destructive,
}

impl StopMode {
    fn preserve_sessions(self) -> bool {
        matches!(self, Self::WarmRestart { .. })
    }
}

// The record disappears before its owner's flock is released. Only the
// lock probe completes a stop, including one entered during that window.
async fn stop_daemon(
    lock_path: &Path,
    record_path: &Path,
    timeout: Duration,
) -> Result<Option<u32>> {
    stop_daemon_with_mode(lock_path, record_path, timeout, StopMode::Destructive).await
}

async fn stop_daemon_with_mode(
    lock_path: &Path,
    record_path: &Path,
    timeout: Duration,
    mode: StopMode,
) -> Result<Option<u32>> {
    #[cfg(test)]
    let timeout = lifecycle_tests::timeout(timeout);
    #[cfg(test)]
    let graceful_timeout = lifecycle_tests::graceful_timeout(GRACEFUL_STOP_TIMEOUT);
    #[cfg(not(test))]
    let graceful_timeout = GRACEFUL_STOP_TIMEOUT;
    #[cfg(test)]
    let signal_grace = lifecycle_tests::signal_grace(SIGNAL_STOP_GRACE);
    #[cfg(not(test))]
    let signal_grace = SIGNAL_STOP_GRACE;

    let started = Instant::now();
    let initial_deadline = started + timeout;
    let mut attempt = StopAttempt::Pending;
    let mut replaced_during_stop = false;
    let target_sidecar_epoch = record_path
        .parent()
        .and_then(Path::parent)
        .and_then(chan_server::read_sidecar_owner_epoch);
    let stopped_pid = loop {
        if !daemon_lock_held(lock_path) {
            clear_stale_record(lock_path, record_path);
            break attempt.pid();
        }
        // If another daemon already replaced the one we began stopping, the
        // original target has exited; never signal the replacement.
        if let StopAttempt::Graceful { record, .. } | StopAttempt::Signalled { record, .. } =
            &attempt
        {
            if replaced_by_other_daemon(record_path, record) {
                replaced_during_stop = true;
                break Some(record.pid);
            }
        }
        match &attempt {
            StopAttempt::Pending => {
                if let Some(record) = live_daemon_record(lock_path, record_path) {
                    eprintln!(
                        "chan devserver: stopping the running daemon (pid {}).",
                        record.pid
                    );
                    // Send shutdown FIRST (never pre-draining hosted terminals
                    // before signaling shutdown) so invoking `chan devserver
                    // stop` from inside a hosted terminal actually shuts down
                    // the daemon before the server drains and closes the
                    // caller's own PTY. Server-side shutdown drains mounted
                    // and pending sidecar sessions, and the post-exit sweep
                    // below verifies zero shims linger after the daemon exits.
                    let shutdown_outcome = match recorded_daemon_addr(&record) {
                        Some(addr) => {
                            request_daemon_shutdown(record.pid, addr, mode.preserve_sessions())
                                .await
                        }
                        None => crate::devserver::management::ShutdownRequestOutcome::Failed(
                            "daemon address unavailable".into(),
                        ),
                    };
                    // Re-check lock and identity right after awaiting HTTP:
                    // the target may have exited or been replaced while the
                    // request was in flight.
                    if !daemon_lock_held(lock_path) {
                        clear_stale_record(lock_path, record_path);
                        break Some(record.pid);
                    }
                    if replaced_by_other_daemon(record_path, &record) {
                        replaced_during_stop = true;
                        break Some(record.pid);
                    }
                    match shutdown_outcome {
                        crate::devserver::management::ShutdownRequestOutcome::Accepted => {
                            let escalate_at =
                                (Instant::now() + graceful_timeout).min(initial_deadline);
                            attempt = StopAttempt::Graceful {
                                record,
                                escalate_at,
                            };
                            continue;
                        }
                        crate::devserver::management::ShutdownRequestOutcome::LegacyUnsupported => {
                            // One-release upgrade compatibility (`v0.140.0`
                            // has no `/api/devserver/shutdown` route and no
                            // live sidecar shims): fall back cleanly to
                            // ordinary terminate signal even without `--force`.
                            if !live_record(lock_path, &record) {
                                replaced_during_stop = true;
                                break Some(record.pid);
                            }
                            eprintln!(
                                "chan devserver: daemon (pid {}) predates graceful shutdown \
                                 endpoint; sending terminate signal.",
                                record.pid
                            );
                            signal_daemon_for_mode(record.pid, StopMode::Destructive);
                            let signal_deadline =
                                initial_deadline.max(Instant::now() + signal_grace);
                            attempt = StopAttempt::Signalled {
                                record,
                                deadline: signal_deadline,
                            };
                        }
                        crate::devserver::management::ShutdownRequestOutcome::Failed(_) => {
                            // On warm restart without `--force`, never silently
                            // fall back to an OS signal if the daemon did not
                            // acknowledge `preserve_sessions: true`.
                            if matches!(mode, StopMode::WarmRestart { force: false }) {
                                anyhow::bail!(
                                    "chan devserver: could not confirm warm shutdown with the running \
                                     daemon (pid {}); live terminal sessions were left untouched. \
                                     Retry with --force for a crash-grade takeover or --kill-sessions \
                                     to close terminals.",
                                    record.pid
                                );
                            }
                            // Re-corroborate the original record before falling
                            // back to an OS signal so a recycled PID is never
                            // signalled.
                            if !live_record(lock_path, &record) {
                                replaced_during_stop = true;
                                break Some(record.pid);
                            }
                            // On `--force` warm takeover after an unacknowledged
                            // warm POST, Unix sends SIGKILL (matching Windows
                            // TerminateProcess) rather than SIGTERM, which
                            // would run destructive `drain_terminal_sessions`
                            // and kill live shims.
                            signal_daemon_for_mode(record.pid, mode);
                            let signal_deadline =
                                initial_deadline.max(Instant::now() + signal_grace);
                            attempt = StopAttempt::Signalled {
                                record,
                                deadline: signal_deadline,
                            };
                        }
                    }
                }
            }
            StopAttempt::Graceful {
                record,
                escalate_at,
            } => {
                if Instant::now() >= *escalate_at {
                    let record = record.clone();
                    // Re-check lock and original record corroboration right
                    // before escalation so a recycled PID or replacement daemon
                    // is never signalled.
                    if !daemon_lock_held(lock_path) {
                        clear_stale_record(lock_path, record_path);
                        break Some(record.pid);
                    }
                    if replaced_by_other_daemon(record_path, &record)
                        || !live_record(lock_path, &record)
                    {
                        break Some(record.pid);
                    }
                    // On warm restart without `--force`, refuse to escalate an
                    // acknowledged slow warm drain into `SIGKILL` (matching
                    // `launchd` and CLI help).
                    if matches!(mode, StopMode::WarmRestart { force: false }) {
                        anyhow::bail!(
                            "chan devserver: daemon (pid {}) acknowledged warm shutdown but did \
                             not exit within {}s; retry with --force for a crash-grade takeover \
                             or --kill-sessions to close terminals.",
                            record.pid,
                            started.elapsed().as_secs()
                        );
                    }
                    // On `--force` warm restart escalation, send SIGKILL on
                    // Unix (TerminateProcess on Windows) so a wedged daemon
                    // dies crash-grade without running destructive session
                    // drain. On destructive stop, send SIGTERM
                    // (TerminateProcess on Windows).
                    eprintln!(
                        "chan devserver: daemon (pid {}) did not exit after graceful shutdown request; sending terminate signal.",
                        record.pid
                    );
                    signal_daemon_for_mode(record.pid, mode);
                    let signal_deadline = Instant::now() + signal_grace;
                    attempt = StopAttempt::Signalled {
                        record,
                        deadline: signal_deadline,
                    };
                    // Enter the dedicated post-signal release window before
                    // checking the deadline.
                    continue;
                }
            }
            StopAttempt::Signalled { .. } => {}
        }
        let active_deadline = match &attempt {
            StopAttempt::Pending => initial_deadline,
            StopAttempt::Graceful { escalate_at, .. } => *escalate_at,
            StopAttempt::Signalled { deadline, .. } => *deadline,
        };
        if Instant::now() >= active_deadline {
            match &attempt {
                StopAttempt::Pending => {
                    anyhow::bail!(
                        "chan devserver: the daemon lock {} is held by a process that wrote no pidfile \
                         and did not release it within 15s; stop that process (on Linux, fuser {} \
                         names it) and retry.",
                        lock_path.display(),
                        lock_path.display()
                    );
                }
                StopAttempt::Graceful { .. } => {
                    continue;
                }
                StopAttempt::Signalled { record, .. } => {
                    anyhow::bail!(
                        "chan devserver: the self-managed daemon (pid {}) did not stop after {}s.",
                        record.pid,
                        started.elapsed().as_secs()
                    );
                }
            }
        }
        pause_stop(
            Duration::from_millis(100)
                .min(active_deadline.saturating_duration_since(Instant::now())),
        )
        .await;
    };

    // On destructive stop / `--kill-sessions`, once the daemon has exited (and
    // was not replaced by a newer daemon during stop), sweep any orphaned or
    // lingering live sidecars belonging to this CHAN_HOME (serialized on
    // existing sidecar-owner.lock without creating it). When server-side
    // shutdown drain already closed every session and removed the manifest,
    // this sweep finds zero shims and returns immediately.
    if matches!(mode, StopMode::Destructive)
        && !replaced_during_stop
        && !daemon_lock_held(lock_path)
    {
        if let Some(chan_home) = record_path.parent().and_then(Path::parent) {
            sweep_orphaned_sidecars_or_bail(chan_home, target_sidecar_epoch).await?;
        }
    }
    Ok(stopped_pid)
}

async fn sweep_orphaned_sidecars_or_bail(
    chan_home: &Path,
    expected_epoch: Option<u64>,
) -> Result<()> {
    #[cfg(test)]
    {
        let _ = (chan_home, expected_epoch);
        Ok(())
    }
    #[cfg(not(test))]
    {
        let closed = chan_server::sweep_orphaned_sidecars_for_stop(chan_home, None, expected_epoch)
            .await
            .context("chan devserver: could not confirm all orphaned sidecar terminals stopped")?;
        if closed > 0 {
            eprintln!("chan devserver: closed {closed} orphaned sidecar terminal(s).");
        }
        Ok(())
    }
}

async fn request_daemon_shutdown(
    pid: u32,
    addr: SocketAddr,
    preserve_sessions: bool,
) -> crate::devserver::management::ShutdownRequestOutcome {
    #[cfg(test)]
    if let Some(outcome) = lifecycle_tests::graceful_shutdown_outcome(pid, addr) {
        let _ = preserve_sessions;
        return outcome;
    }
    let outcome =
        crate::devserver::management::request_devserver_shutdown(addr, preserve_sessions).await;
    match &outcome {
        crate::devserver::management::ShutdownRequestOutcome::Accepted => {
            tracing::debug!(
                pid,
                %addr,
                preserve_sessions,
                "devserver accepted graceful shutdown request"
            );
        }
        crate::devserver::management::ShutdownRequestOutcome::LegacyUnsupported => {
            tracing::debug!(
                pid,
                %addr,
                preserve_sessions,
                "legacy devserver answered 404/405 on shutdown endpoint"
            );
        }
        crate::devserver::management::ShutdownRequestOutcome::Failed(reason) => {
            tracing::debug!(
                pid,
                %addr,
                preserve_sessions,
                %reason,
                "graceful devserver shutdown request failed"
            );
        }
    }
    outcome
}

fn signal_daemon_for_mode(pid: u32, mode: StopMode) {
    let force_kill = mode.preserve_sessions();
    #[cfg(test)]
    if lifecycle_tests::signal_with_kind(pid, force_kill) {
        return;
    }
    if force_kill {
        chan_workspace::daemon_lock::signal_kill(pid);
    } else {
        chan_workspace::daemon_lock::signal_terminate(pid);
    }
}

async fn pause_stop(duration: Duration) {
    #[cfg(test)]
    if lifecycle_tests::wait() {
        return;
    }
    tokio::time::sleep(duration).await;
}

async fn watchdog(record: DaemonRecord) -> Result<()> {
    eprintln!(
        "chan devserver: attached to the running self-managed daemon (pid {}) on {}; \
         Ctrl-C to detach.",
        record.pid, record.addr
    );
    // The subject deliberately omits the pid: the watchdog re-pins to a
    // restarted daemon's pid, so a pid baked in here would go stale.
    crate::devserver::watchdog::run_health_watchdog(
        &record.addr,
        crate::devserver::watchdog::DaemonLiveness::Chan {
            record_path: daemon_record_path(),
            pid: record.pid,
        },
        "self-managed daemon",
    )
    .await
}

/// Read at most [`MAX_LOG_TAIL_BYTES`] from the end of `path`, return up to
/// the last 30 lines, and redact devserver bearer tokens (`?t=...`, `&t=...`,
/// `CHAN_DEVSERVER_TOKEN=...`) so failure diagnostics never leak secrets to
/// stderr.
pub(crate) fn recent_log_tail(path: &Path) -> String {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) => return format!("(could not read {}: {e})", path.display()),
    };
    let len = match file.metadata() {
        Ok(meta) => meta.len(),
        Err(e) => return format!("(could not read {}: {e})", path.display()),
    };
    let start = len.saturating_sub(MAX_LOG_TAIL_BYTES);
    if start > 0 {
        if let Err(e) = file.seek(SeekFrom::Start(start)) {
            return format!("(could not read {}: {e})", path.display());
        }
    }
    let mut buf = Vec::new();
    if let Err(e) = file.take(MAX_LOG_TAIL_BYTES).read_to_end(&mut buf) {
        return format!("(could not read {}: {e})", path.display());
    }
    let text = String::from_utf8_lossy(&buf);
    // Drop the leading partial line when we sought into the middle of the file.
    // If the seeked tail contains no newline at all, return empty rather than
    // emitting a mid-line fragment that could begin after a token marker.
    let body = if start > 0 {
        match text.find('\n') {
            Some(idx) => &text[idx + 1..],
            None => "",
        }
    } else {
        text.as_ref()
    };
    let mut tail: Vec<String> = body.lines().rev().take(30).map(redact_log_line).collect();
    tail.reverse();
    tail.join("\n")
}

/// Redact devserver bearer values in log lines (`CHAN_DEVSERVER_TOKEN=...` and
/// `?t=...` / `&t=...` query parameters) before printing to stderr.
fn redact_log_line(line: &str) -> String {
    let line = redact_marker_value(line, "CHAN_DEVSERVER_TOKEN=");
    let line = redact_marker_value(&line, "?t=");
    redact_marker_value(&line, "&t=")
}

fn redact_marker_value(input: &str, marker: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(marker) {
        let value_start = pos + marker.len();
        out.push_str(&rest[..value_start]);
        let after = &rest[value_start..];
        let value_len = after
            .find(|c: char| c.is_whitespace() || matches!(c, '&' | '#' | '\'' | '"' | ')' | ','))
            .unwrap_or(after.len());
        if value_len > 0 {
            out.push_str("[REDACTED]");
        }
        rest = &after[value_len..];
    }
    out.push_str(rest);
    out
}

/// `-v`: print the daemon subsystem and the files it touches.
fn print_daemon_paths(lock_path: &Path, record_path: &Path, log_path: &Path) {
    eprintln!("chan devserver: subsystem=chan (self-managed background daemon)");
    eprintln!("  pidfile: {}", record_path.display());
    eprintln!("  lock:    {}", lock_path.display());
    eprintln!("  log:     {}", log_path.display());
    eprintln!(
        "  config:  {}",
        chan_workspace::paths::config_dir()
            .join("devserver")
            .join("config.json")
            .display()
    );
}

#[cfg(test)]
mod address_tests {
    use super::*;

    #[test]
    fn readiness_ignores_proxy() {
        use crate::test_env::http_proxy::{check, Route};
        check(
            "devserver_daemon::address_tests::readiness_ignores_proxy",
            vec![Route {
                method: "GET",
                path: "/api/health",
                token: None,
                body: "{}",
            }],
            0,
            |addr| async move {
                let dir = tempfile::tempdir().unwrap();
                let lock_path = dir.path().join("daemon.lock");
                let record_path = dir.path().join("daemon.json");
                let DaemonAcquire::Daemon(_lock) =
                    DaemonLock::acquire(&lock_path, &record_path, &addr.to_string(), false)
                        .unwrap()
                else {
                    panic!("test owns the daemon fixture lock");
                };
                let record = ready_record(addr, &lock_path, &record_path).await.unwrap();
                assert_eq!(record.unwrap().pid, std::process::id());
            },
        );
    }

    #[tokio::test]
    async fn address_mismatch_names_real_management_commands() {
        let record = DaemonRecord {
            pid: 1,
            creation_time: 0,
            addr: "127.0.0.1:8787".into(),
            started_at: "2026-01-01T00:00:00Z".into(),
        };
        let error = attach_existing(
            record,
            "127.0.0.1:9898".parse().unwrap(),
            Path::new("unused-daemon.log"),
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("chan devserver restart --service=chan"),
            "{error}"
        );
        assert!(
            error.contains("chan devserver stop --service=chan"),
            "{error}"
        );
        assert!(
            error.contains("with the options it was started with (including tunnel options)"),
            "{error}"
        );
        assert!(
            error.contains("setting --bind 127.0.0.1 and --port 9898"),
            "{error}"
        );
        assert!(error.contains("--force"), "{error}");
        assert!(!error.contains("--restart"), "{error}");
        assert!(!error.contains("--stop"), "{error}");
    }
}

#[cfg(test)]
mod command_tests {
    use super::*;

    /// An absolute path under the temporary directory, which is absolute on
    /// every platform.
    fn absolute(name: &str) -> PathBuf {
        std::env::temp_dir().join(name)
    }

    fn command_for(home: &DaemonHome) -> Command {
        daemon_command(
            Path::new("chan"),
            "127.0.0.1:0".parse().unwrap(),
            None,
            home,
            Vec::new(),
        )
    }

    /// From an AppImage the daemon is the AppImage again, through the
    /// `chan` wrapper: it gets the user's `LD_LIBRARY_PATH` and `PATH`, none
    /// of this process's mount, so its own runtime adds one block and its
    /// terminals get the user's values back.
    #[cfg(unix)]
    #[test]
    fn the_daemon_gets_the_users_environment_not_this_mount() {
        let mount = "/tmp/.mount_ChanCLI";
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
        let path = ["usr/bin/", "usr/sbin/", "usr/games/", "bin/", "sbin/"]
            .map(|entry| format!("{mount}/{entry}"))
            .join(":");
        let parent: Vec<(std::ffi::OsString, std::ffi::OsString)> = [
            ("APPDIR", mount.to_string()),
            ("APPIMAGE", "/home/u/Applications/Chan.AppImage".to_string()),
            ("LD_LIBRARY_PATH", format!("{ld}:")),
            ("PATH", format!("{path}:/usr/local/bin:/usr/bin")),
        ]
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
        let home = DaemonHome::from_parts(&absolute("launch"), &absolute("home"), false, true);
        let cmd = daemon_command(
            Path::new("/home/u/.local/bin/chan"),
            "127.0.0.1:0".parse().unwrap(),
            None,
            &home,
            parent,
        );
        let env = |key: &str| {
            cmd.get_envs()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.map(std::ffi::OsStr::to_os_string))
        };
        assert_eq!(env("LD_LIBRARY_PATH"), Some(None));
        assert_eq!(env("PATH"), Some(Some("/usr/local/bin:/usr/bin".into())));
        assert_eq!(env("APPIMAGE"), Some(None));
        assert_eq!(env("APPDIR"), Some(None));
    }

    /// The detached daemon runs in the resolved chan home, not in the
    /// directory the launching shell stood in, so it keeps no folder or
    /// mount of the user's busy for as long as it runs.
    #[test]
    fn the_daemon_runs_in_the_resolved_chan_home() {
        let home = DaemonHome::from_parts(&absolute("launch"), &absolute("home"), true, true);
        assert_eq!(
            command_for(&home).get_current_dir(),
            Some(absolute("home").as_path()),
            "the daemon keeps the launching shell's directory"
        );
    }

    fn handed_chan_home(cmd: &Command) -> Option<&std::ffi::OsStr> {
        cmd.get_envs()
            .find(|(key, _)| *key == "CHAN_HOME")
            .and_then(|(_, value)| value)
    }

    /// With no override and a home that resolves, the daemon is not handed
    /// CHAN_HOME: it resolves the same home from any directory, and a
    /// CHAN_HOME it did not need would read as an override to everything it
    /// spawns.
    #[test]
    fn a_home_that_resolves_is_not_handed_to_the_daemon() {
        let home = DaemonHome::from_parts(&absolute("launch"), &absolute("home"), false, true);
        assert_eq!(handed_chan_home(&command_for(&home)), None);
    }

    /// An override is handed to the daemon as an absolute path: a relative
    /// one, left to inheritance, would resolve against the daemon's own
    /// directory.
    #[test]
    fn a_relative_override_is_handed_to_the_daemon_as_an_absolute_path() {
        let home =
            DaemonHome::from_parts(&absolute("launch"), Path::new("relative-home"), true, true);
        let cmd = command_for(&home);
        let expected = absolute("launch").join("relative-home");
        assert_eq!(handed_chan_home(&cmd), Some(expected.as_os_str()));
        assert_eq!(cmd.get_current_dir(), Some(expected.as_path()));
    }

    /// With no home to resolve, the daemon is handed the home its parent
    /// resolved: the fallback makes a fresh directory per process, so the
    /// two would otherwise split.
    #[test]
    fn a_home_less_parent_hands_the_daemon_its_resolved_home() {
        let home = DaemonHome::from_parts(&absolute("launch"), &absolute("fallback"), false, false);
        assert_eq!(
            handed_chan_home(&command_for(&home)),
            Some(absolute("fallback").as_os_str())
        );
    }

    /// The daemon child gets the WireGuard file's path on argv, beside the
    /// endpoint, and never its contents: the token stays the only secret the
    /// parent hands over, through the environment.
    #[test]
    fn the_daemon_is_handed_the_wireguard_path_not_the_file() {
        const PRIVATE_KEY: &str = "yAnz5TF+lXXJte14tji3zlMNq+hd2rYUIgJBgB3fBmk=";
        let config = chan_wireguard::config::Config::parse(&format!(
            "[Interface]\nPrivateKey = {PRIVATE_KEY}\nAddress = 10.7.0.2/32\n\
             [Peer]\nPublicKey = xTIBA5rboUvnH4htodjb6e697QjLERt1NAB4mZqp8Dg=\n\
             Endpoint = 192.0.2.1:51820\nAllowedIPs = 10.7.0.1/32\n"
        ))
        .unwrap();
        let home = DaemonHome::from_parts(&absolute("launch"), &absolute("home"), false, true);
        let cmd = daemon_command(
            Path::new("chan"),
            "127.0.0.1:0".parse().unwrap(),
            Some(chan_server::DevserverTunnel {
                tunnel_url: "http://10.7.0.1:4443/v1/tunnel".into(),
                token: "chan_pat_a".into(),
                name: "box".into(),
                wireguard: Some(chan_server::DevserverWireguard::File {
                    path: absolute("wg dir").join("chan.conf"),
                    config: Box::new(config),
                }),
            }),
            &home,
            Vec::new(),
        );
        let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        let mut expected = std::ffi::OsString::from("--tunnel-wireguard=");
        expected.push(absolute("wg dir").join("chan.conf"));
        assert!(args.contains(&expected.as_os_str()), "{args:?}");
        for arg in &args {
            assert!(
                !arg.to_string_lossy().contains(PRIVATE_KEY),
                "argv carries the key: {args:?}"
            );
        }
        assert!(cmd
            .get_envs()
            .any(|(key, value)| key == "CHAN_TUNNEL_TOKEN" && value.is_some()));
    }

    #[test]
    fn the_daemon_is_handed_the_gateway_origin_for_enrolled_wireguard() {
        let (secret, _) = chan_wireguard::config::generate_keypair();
        let (_, peer_pub) = chan_wireguard::config::generate_keypair();
        let private_b64 = chan_wireguard::config::encode_private_key(&secret);
        let enrolled = chan_server::EnrolledWireguard {
            gateway_origin: "https://gw.example.com".into(),
            key_path: absolute("home").join("devserver/wireguard.key"),
            state_path: Some(absolute("home").join("devserver/gateway.json")),
            private_key: secret,
            preshared_key: None,
            addresses: vec![chan_wireguard::config::Cidr::parse("10.7.0.2/32").unwrap()],
            allowed_ips: vec![chan_wireguard::config::Cidr::parse("10.7.0.0/16").unwrap()],
            ingress_addresses: vec!["10.7.0.1".parse().unwrap()],
            persistent_keepalive: Some(25),
            ingresses: vec![chan_server::EnrolledIngress {
                id: "proxy-1".into(),
                endpoint: chan_wireguard::config::Endpoint::parse("192.0.2.1:51820").unwrap(),
                public_key: peer_pub,
            }],
            discovery_client: None,
        };
        let home = DaemonHome::from_parts(&absolute("launch"), &absolute("home"), false, true);
        let cmd = daemon_command(
            Path::new("chan"),
            "127.0.0.1:0".parse().unwrap(),
            Some(chan_server::DevserverTunnel {
                tunnel_url: "https://proxy.example.com/v1/tunnel".into(),
                token: "chan_pat_a".into(),
                name: "box".into(),
                wireguard: Some(chan_server::DevserverWireguard::Enrolled(Box::new(
                    enrolled,
                ))),
            }),
            &home,
            Vec::new(),
        );
        let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        assert!(
            args.contains(&std::ffi::OsStr::new(
                "--tunnel-gateway=https://gw.example.com"
            )),
            "{args:?}"
        );
        for arg in &args {
            assert!(
                !arg.to_string_lossy().contains(&private_b64),
                "argv carries private key: {args:?}"
            );
        }
    }

    #[test]
    fn daemon_and_restarter_scrub_terminal_session_env_while_keeping_home_and_tunnel() {
        let home = DaemonHome::from_parts(&absolute("launch"), &absolute("home"), true, true);
        let tunnel = || {
            Some(chan_server::DevserverTunnel {
                tunnel_url: "https://proxy.example.com/v1/tunnel".into(),
                token: "chan_pat_keep".into(),
                name: "box".into(),
                wireguard: None,
            })
        };
        let daemon = daemon_command(
            Path::new("chan"),
            "127.0.0.1:8787".parse().unwrap(),
            tunnel(),
            &home,
            Vec::new(),
        );
        let restarter = restarter_command(
            Path::new("chan"),
            crate::cli::RestartBackend::Chan,
            "127.0.0.1:8787".parse().unwrap(),
            None,
            true,
            false,
            tunnel(),
            &home,
            Vec::new(),
        );
        for (label, cmd) in [("daemon", &daemon), ("restarter", &restarter)] {
            let env_of = |key: &str| {
                cmd.get_envs()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| value.map(std::ffi::OsStr::to_os_string))
            };
            for key in chan_server::CHAN_SPAWN_ENV_KEYS
                .iter()
                .chain(EXTRA_SCRUB_ENV_KEYS.iter())
            {
                assert_eq!(
                    env_of(key),
                    Some(None),
                    "{label} must remove inherited {key}"
                );
            }
            assert_eq!(
                env_of("CHAN_HOME"),
                Some(Some(absolute("home").into_os_string())),
                "{label} must preserve CHAN_HOME"
            );
            assert_eq!(
                env_of("CHAN_TUNNEL_TOKEN"),
                Some(Some("chan_pat_keep".into())),
                "{label} must preserve CHAN_TUNNEL_TOKEN"
            );
        }
        let args: Vec<&std::ffi::OsStr> = restarter.get_args().collect();
        assert_eq!(args[0], "__restart-devserver");
        assert!(args.contains(&std::ffi::OsStr::new("--backend=chan")));
        assert!(args.contains(&std::ffi::OsStr::new("--bind=127.0.0.1")));
        assert!(args.contains(&std::ffi::OsStr::new("--port=8787")));
        assert!(args.contains(&std::ffi::OsStr::new("--force")));
        assert!(args.contains(&std::ffi::OsStr::new(
            "--tunnel-url=https://proxy.example.com/v1/tunnel"
        )));
        for arg in &args {
            assert!(
                !arg.to_string_lossy().contains("chan_pat_keep"),
                "restarter argv must not leak tunnel token: {args:?}"
            );
        }
    }

    #[test]
    fn launchd_restarter_command_targets_launchd_backend() {
        let home = DaemonHome::from_parts(&absolute("launch"), &absolute("home"), false, true);
        let cmd = restarter_command(
            Path::new("chan"),
            crate::cli::RestartBackend::Launchd,
            "127.0.0.1:8787".parse().unwrap(),
            Some("127.0.0.1:8790".parse().unwrap()),
            false,
            true,
            None,
            &home,
            Vec::new(),
        );
        let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        assert_eq!(
            args,
            vec![
                std::ffi::OsStr::new("__restart-devserver"),
                std::ffi::OsStr::new("--backend=launchd"),
                std::ffi::OsStr::new("--bind=127.0.0.1"),
                std::ffi::OsStr::new("--port=8787"),
                std::ffi::OsStr::new("--kill-sessions"),
                std::ffi::OsStr::new("--old-addr=127.0.0.1:8790"),
            ]
        );
        let env_of = |key: &str| {
            cmd.get_envs()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.map(std::ffi::OsStr::to_os_string))
        };
        assert_eq!(env_of("CHAN_TUNNEL_URL"), Some(None));
        assert_eq!(env_of("CHAN_TUNNEL_TOKEN"), Some(None));
        assert_eq!(env_of("CHAN_TUNNEL_WIREGUARD"), Some(None));
        assert_eq!(env_of("CHAN_TUNNEL_GATEWAY"), Some(None));
    }

    #[test]
    fn no_tunnel_daemon_removes_inherited_chan_tunnel_url() {
        let home = DaemonHome::from_parts(&absolute("launch"), &absolute("home"), false, true);
        let cmd = daemon_command(
            Path::new("chan"),
            "127.0.0.1:8787".parse().unwrap(),
            None,
            &home,
            Vec::new(),
        );
        let env_of = |key: &str| {
            cmd.get_envs()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.map(std::ffi::OsStr::to_os_string))
        };
        assert_eq!(env_of("CHAN_TUNNEL_URL"), Some(None));
        assert_eq!(env_of("CHAN_TUNNEL_TOKEN"), Some(None));
    }

    #[test]
    fn recent_log_tail_redacts_bearer_tokens_and_bounds_read() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("devserver.log");
        // Keep total line count well under the 30-line tail cap (5 lines total)
        // so omitting EARLY_SENTINEL_BEFORE_TAIL proves the 64 KiB byte bound
        // rather than the 30-line cap.
        let mut content = String::from("EARLY_SENTINEL_BEFORE_TAIL\n");
        content.push_str(&"x".repeat((MAX_LOG_TAIL_BYTES as usize) + 4096));
        content.push('\n');
        content.push_str(
            "chan devserver: listening on http://127.0.0.1:8787/?t=secret_tok_123&foo=bar\n",
        );
        content.push_str("CHAN_DEVSERVER_TOKEN=secret_tok_123\n");
        content.push_str("chan devserver: failed to bind address\n");
        std::fs::write(&log, content).unwrap();

        let tail = recent_log_tail(&log);
        assert!(
            !tail.contains("secret_tok_123"),
            "bearer leaked into tail:\n{tail}"
        );
        assert!(
            !tail.contains("EARLY_SENTINEL_BEFORE_TAIL"),
            "tail read past MAX_LOG_TAIL_BYTES"
        );
        assert!(
            tail.contains("http://127.0.0.1:8787/?t=[REDACTED]&foo=bar"),
            "launch URL token was not redacted:\n{tail}"
        );
        assert!(
            tail.contains("CHAN_DEVSERVER_TOKEN=[REDACTED]"),
            "marker token was not redacted:\n{tail}"
        );
        assert!(
            tail.contains("chan devserver: failed to bind address"),
            "failure line missing from tail:\n{tail}"
        );

        // A >64 KiB file with no newlines in the seeked tail must return empty
        // instead of emitting a mid-line fragment that might start after `?t=`.
        let newline_free = dir.path().join("newline-free.log");
        let mut one_line = "CHAN_DEVSERVER_TOKEN=".to_string();
        one_line.push_str(&"a".repeat((MAX_LOG_TAIL_BYTES as usize) + 1024));
        std::fs::write(&newline_free, one_line).unwrap();
        assert_eq!(
            recent_log_tail(&newline_free),
            "",
            "seeked newline-free tail must not emit a mid-line fragment"
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::open_daemon_log;

    fn mode_of(path: &std::path::Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn daemon_log_is_created_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("devserver").join("devserver.log");

        let _handles = open_daemon_log(&log).unwrap();

        assert_eq!(mode_of(&log), 0o600);
    }

    /// The common case: the log exists from an earlier start, so the create
    /// mode never applies and only the chmod keeps the token off the group
    /// and other bits.
    #[test]
    fn daemon_log_from_an_earlier_start_is_narrowed_before_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("devserver.log");
        std::fs::write(&log, b"CHAN_DEVSERVER_TOKEN=tok_abc\n").unwrap();
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();

        let _handles = open_daemon_log(&log).unwrap();

        assert_eq!(mode_of(&log), 0o600);
        assert_eq!(
            std::fs::read(&log).unwrap(),
            b"CHAN_DEVSERVER_TOKEN=tok_abc\n",
            "reuse must append, not truncate"
        );
    }
}

#[cfg(test)]
mod lifecycle_tests;
